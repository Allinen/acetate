# Changelog

## 0.4.9 - 2026-12-05

Intermediate release before 0.5.0, some stuff is incomplete

### Features

- Parse: takes drop:, words whose brackets are cut from titles (drop:cdq,leak cuts [CDQ] and (Leak, CDQ), crediting nobody). Only the words typed: a bracket with anything else in it stays, and there's no default list, so tags are kept unless asked
- Lists loop at their end and shuffle plays in rounds, with a Play order setting per device (Settings → Sound): start over (a single track stops; default), always, or stop; shuffle every track once per round (default) or fully at random; a new order each round (default, never starting with the track that just ended) or the same one. The player bar shows the place within the round
- Lost song listings
- Spotify as a built-in platform: track (song_id, isrc), album (album_id, upc) and artist sources, read from open.spotify.com links with or without a country prefix
- VK as a built-in platform: track sources keyed by <owner_id>_<audio_id>, with the upload date
- Acetate-audioprint, measurements of audio files and comparisons between two recordings
- Sources have a secondary_source flag
- A redone share link page with a Download button
- Proposals for tracks, lost songs and accounts (useful for external tools for the library, or you want to review changes before accepting them) - WIP

### Fixes

- The Review page's bulk tools unmark the marked tracks they settle. A track whose proposal was adopted (or flag rejected or marked done) but had another kind's flag stayed in the list, hidden by the chip and still marked until Esc; now it leaves the marks once it has no open flag of the tool's kind, and a stale proposal's track stays marked to try again
- Synced lines keep brackets that start their words, like Genius's [?] for words nobody is sure of; the parser dropped any bracket after a line's times that wasn't a time or [lang:…], so "[00:12.34][?] words" showed only "words" and "[00:12.34][?]" an empty line
- Lyrics count as synced only when a line has an LRC time, read as the apps read one, instead of any line starting with "[" and a digit; plain lyrics with a line like [2x] or [1st verse] were marked synced, so Android showed nothing for them and downloaded files didn't get them in their tags. Migration 0081 recomputes the stored ones (their tracks reach the apps in the next catalog delta), and Android shows lyrics said to be synced with no line it can time as plain ones, as desktop does

### Performance

- Load a page's extras in a few queries, found through the links' indexes

## 0.4.8 - 2026-11-28

### Features

- Proposals adopted in bulk: POST /api/review/adopt takes up to 1,000 flags and adopts each as one adopted by itself (a track edited since stays open as stale), answering what was adopted, stale, refused or missing, with a preview; the Review page's bulk tools for proposals list them by tool and run, to preview, adopt or reject a run at a time; the bulk tools act on the marked tracks when there are any; Python catalog() (gzip, rows as dicts) and adopt_many (API_VERSION 11)

### Fixes

- Next no longer stops playback. A track started while another played could get the next track fetched into the old track's slot, so Next and the track's end went on to nothing until a track was started again; the next track is now fetched only once the new one is handed over. Next starts the next track like any other (reusing the file fetched ahead) instead of telling the audio thread to go on to its slot, which stopped playback when the slot had just been used up (Next pressed twice, or the track ending at that moment)

## 0.4.7 - 2026-11-27

### Features

- Settings → Users can copy a person's session token to the clipboard, given their password, for bots and scripts that authenticate with a bearer token
- Lost songs: songs whose audio the library doesn't have (deleted uploads, songs only a snippet is left of) can be kept on their artists' pages, with their status, what is known of them, images and snippets as files, and where they were as sources. They're extras of the new kind *lost song*. In edit mode, an artist's page has **New lost song…**
- A track that turns up with a lost song's platform id gets a *lost song found* flag. On the Review page, **It's this song** gives the track the lost song's sources and takes the lost song off
- Tools can propose lost songs (`POST /api/lost-songs`, with `preview`). The Review page lists them so you can accept them or take them off. `POST /api/lookup/sources` finds lost songs too (`kind: "lost_song"`), and `GET /api/lost-songs` lists them
- Python library: `create_lost_song`, `lost_songs` and `add_extra_files`

## 0.4.6 - 2026-11-27

### Upgrading

- Update the apps along with the server. The API version is now 9, and apps from 0.4.5 and earlier can't talk to a 0.4.6 server (or the other way round)
- Optionally run `acetate reread-dates --dry-run`, then `acetate reread-dates`, to fill in release dates that were imported as only a year when the file's tags have the full date somewhere else (see below)
- Optionally run `acetate reprobe-extras` so images added to extras before this release are shown and served as images

### Features

- Proposals: a script or a language model can suggest changes to a track (fields, a new version, sources) with where it found them, instead of making the changes itself. They show up on the Review page with each field as it is and as proposed. **Adopt** makes the edit as you, and **Reject…** asks why so the tool doesn't suggest the same thing again. Adopting is refused if the track was edited after the proposal was made. Tools send proposals through `POST /api/tracks/edit` (see the Review guide)
- Lookups for tools outside Acetate: which files have these bytes (`POST /api/lookup/files`), which tracks have this platform id (`POST /api/lookup/sources`), and tracks by title (`GET /api/tracks/search`)
- Python library: `lookup_files`, `lookup_sources`, `search_tracks`, `search_artists`, `search_albums` and `track` to look things up, plus editing tracks, making proposals and reading review flags back, in both the sync and async clients
- Images in extras are treated as images. Their size and format are read on upload, they're served (and made smaller) like covers, and an image is its own thumbnail
- Desktop: a folder dropped on *Attach extra…* (or picked with *Choose a folder…*) becomes one extra named after the folder, and its files keep their paths inside it (`day 1/IMG_0001.jpg`). While the form is open it takes every file dropped or pasted, images and text files included
- Desktop: an extra's images are shown as a grid on its page, and as a strip on the pages of the artists and tracks it's linked to. A click shows one at full size, and ←/→ go through the rest
- Import: when a file's date tag holds only a year, the full date is taken from elsewhere in its tags if one with the same year exists (ID3v2.3 TDAT, RELEASETIME / RELEASEDATE, a WAV's RIFF INFO ICRD). With no date tag at all, the original release date is used. A full date from a different year isn't used and becomes an import warning instead. The first revision says where the date came from
- `acetate reread-dates [--dry-run]` does the same for tracks already in the library, but only where the date is still what the import read (not given with the upload and not edited since). A single that holds only that track gets the same date
- `acetate reprobe-extras [--dry-run]` reads the dimensions and format of images added to extras before this release

### Fixes

- An extra counts as a video only when it has a video stream, not because of its size
- `acetate verify` counts covers as stored

## 0.4.5 - 2026-11-27

### Upgrading

- With Docker Compose, take the new `deploy/compose.yaml`: it passes every setting in `.env` to the server. Before, only a few named ones got through, and the rest (such as `ACETATE_UPLOAD_DAILY_GB` and `ACETATE_MAX_UPLOAD_MB`) were silently ignored, so check that what's in your `.env` is what you want before restarting

### Features

- Desktop: copy a cover's original image to the clipboard with "Copy cover" on a right-click of a cover, track row or album tile, from a track's or album's commandline, or with Ctrl+C in the original-cover popup
- Desktop: every search field (page commandlines, list filters, form searches, the palette) uses the same keys. Esc leaves the field and keeps what's typed, Backspace on an empty field goes back, and holding Backspace to delete text stops at the empty field instead of going back through pages
- Covers can be up to 50 MiB instead of 20

### Fixes

- Desktop: the app starts when a GPU can't be used (for example when its memory is full) by falling back to the next one. On Linux it first tries the GPU the screens are plugged into, then the software renderer
- Desktop: Esc in a text field only leaves the field, and Esc or Backspace with a dropdown or right-click menu open only closes it. Before, both also went back a page or closed the popup
- Desktop: playlist pages and Liked songs keep their filter, sorting and scroll position when you leave and come back
- Desktop: saving a person or group in Settings → Users no longer brings back the old values, and no longer throws away unsaved edits in other rows
- Desktop: the Settings section for `acetate://` links is named after them, so it no longer reads like an empty list of share links

### Changes

- Dependencies updated across the server and the clients, including rusqlite 0.43, rfd 0.18 and souvlaki 0.9 for the desktop app, and Gradle 9.9 for Android

## 0.4.4 - 2026-11-14

### Security

- Covers taken out of a file's tags are served with a content type read from the bytes, not the one the tags claimed (an upload could put a page on the server's address); stored images go out only as an image format covers are kept in, else as plain bytes, and every answer carries `X-Content-Type-Options: nosniff`
- Someone with `manage_users` who isn't an admin can only put users into groups they are in themselves, since a group also opens the tracks restricted to it
- Smaller cover copies are decoded within size and memory limits
- ffprobe and ffmpeg read videos only as video containers, not as whatever the bytes look like (a concat list could name other files to read)
- A login with a username over 256 bytes is refused before the rate limits keep the name
- Trashing a source checks that the caller can see it before reading it
- App updates stay inside Acetate's releases: the server's version is only used in the download address if it is a plain version, so one with slashes and dots can't point the download (and its checksum) at another repository
- The clients' session file (the login's token) is readable by its owner only
- The downloads of yt-dlp and mdBook in the image and the docs workflow are checked against pinned versions and SHA-256 checksums

### Fixes

- `GET /api/extensions` is open to accounts with `upload` as well as `browse`, so an ingest-only account can use the Python library's `load_extensions()` without being given access to the library

### Changes

- Dependencies updated across the server and the clients, including egui 0.37 and rodio 0.23 for the desktop app

## 0.4.3 - 2026-10-17

- Fix CI migrations

## 0.4.2 - 2026-10-17

- Fix CI test race condition

## 0.4.1 - 2026-10-17

### Fixes

- Playing something in a new, empty listening session now shares it; before, only changes to a session that already had a track were sent

## 0.4.0 - 2026-10-17

### Features

- The desktop track page always shows the track's status, including released, not only the unusual ones
- Listen together: invite-only shared sessions that keep everyone's player in step, and an opt-in list of what others are listening to
- Ctrl+Enter plays the selected album in grids, and release cards on artist pages get the same hover play button as the Albums grid
- Color themes on desktop: six built-in palettes and user-made ones (a copy of the theme in use with its colors changed), chosen in Settings → Appearance and applied live
- Android settings are a page with Sound, Downloads and Account tabs instead of one long dialog
- Color themes on Android, with the palettes moved to the shared core so both clients have the same ones; Settings → Appearance picks one or edits your own

### Fixes

- Esc in the command palette only closes it instead of also going back a page; Backspace on its empty line closes it
- The theme color pickers choose opaque colors, without the opacity and blending options
- The lowest spectrum bars no longer move in lockstep; the FFT window is doubled and bars narrower than one bin interpolate between bins

## 0.3.1 - 2026-10-13

### Features

- With shuffle on, a Play button on a playlist, album or other track list starts at a random track
- The desktop app offers to update to the server's release from the sidebar instead of showing a version-mismatch label; a server older than the app is only warned about
- The Android app updates itself to the server's newer release: the core downloads the APK and checks its checksum (shared with the desktop), the system installer applies it

## 0.3.0 - 2026-10-12

### Changes

- More popups and pages poll a Task instead of an Arc<Mutex<Option>>
- The settings tabs and the edit forms poll a Task (or a Fetched value) instead of an Arc<Mutex<Option>>
- The import pages, the app's share link and the editor's lookups poll a Task
- The catalog's credits, memberships and track/album lookups are flat columns kept in the snapshot instead of rebuilt and held on the heap

### Features

- The server logs in as the app role itself; as_system switches to a limited system role instead of the owner
- Settings → Users in the desktop app: people and their groups, groups and their permissions (GET /api/permissions lists them)
- Health checks on the blob store, run from Settings → Health (or acetate verify --blobs); report-only, new checks are added in one place
- The album page in edit mode lists title, kind, date and artists as rows with the track editor's keys, and changes go through the commandline; the click-to-pick form is gone
- Credited as… has a commandline and Alt+C, and an alias that is still credited opens it with its credits chosen
- A bar starts a fresh command in every commandline (no leftover choices), digits and Backspace first in an empty commandline are the app's keys, Ctrl+7 is Liked songs, Credited as… sets the artist while the line is typed, -alias:Name recredit:yes, and Credited as… moves to Ctrl+B
- Credited as… lists its keys when nothing is typed or a value is done (Tab leaves a space, not the next key), a bar brings the commands back in every commandline, and Liked songs shows its 7 in the sidebar
- A video made into a track plays its sound, copied out of the video as it is, and the video stays an extra linked to the track; Health finds tracks made earlier that play a video file and can take the sound out of them
- Large commandline rework. Commandlines can be declared once as a schema that drives parsing, the choice list and the checks; Credited as… is the first, and takes several artists at once
- The artist and album page commandlines are declared as schemas, with places as n: instead of #N
- The track editor's and track page's commandline is declared as a schema, with places as n: and values instead of #N
- Searches, the palette and the share popup are declared as schemas too, and the old Keys parser is gone
- The commands of every commandline are documented from their declarations, with graphs, and the keys overlay has a Commands tab
- The sidebar's links sit on two rows at 14 pt, Changes, Settings and Trash above Keys and Log out

### Fixes

- Comparing two tracks from the middle shows the seeker there, not at the start
- Credited as… keeps listing a name's choices after a space inside it; TODO: unique artist labels and one completion model
- An album can credit one artist in several roles, and its staged changes show right under the commandline
- The user guide opens at /docs as well as /docs/, and the image builds the book with its command graphs
- The sidebar's Settings, Trash, Keys and Log out are a little smaller, clear of the pane's edge; the command graphs are dropped from the docs

## 0.2.1 - 2026-10-12

0.2.0 was tagged but its desktop packages failed to build (a moved font licence), so nothing was
published under it: this is 0.2.0 with the fix and what came after. Read 0.2.0's notes below too.
The API version is 7, so apps and server have to be updated together (the desktop app offers to
update itself; the phone's dialog links the APK).

### Added

- **Settings → Account (desktop)** has what the web interface used to: change your password, see
  the devices you're logged in on and log any of them out, and list and revoke your share links.
- **Album covers are a draft (desktop).** Making a cover main, moving, trashing, copying and adding
  images, and putting one on all the tracks are kept until you press Save (or Discard), as on the
  phone.

### Changed

- Logging out now ends the session on the server too, instead of only forgetting it here.
- A catalog update sends the playlists and groupings only when one changed, not every time.

### Fixed

- The Linux and Windows packages build again.

## 0.2.0 - 2026-10-12

**Upgrading:** the server and the apps now have to be the same version (see below), so update
the server first and then the apps; the desktop app offers to update itself when it finds the
server newer. Back up the database before updating: a new migration moves the vocabulary into
one table. 

### Added

- **Extensions.** What Acetate knows about a place music comes from (YouTube, SoundCloud,
  NetEase, QQ, Kuwo, stores like Qobuz and Tidal) is now data in `extension.toml` files that the
  server loads and every app reads: the fields of a platform's sources, how a pasted link
  becomes a source, how a link in a file's comment counts. Platforms of your own are added
  with a file, with no rebuild. YouTube's and SoundCloud's metadata reading are small Python
  programs the server runs. The Python library can use such platforms too.
- **Vocabulary, editable.** Statuses, credit roles, album kinds, relations, review flag kinds,
  kinds of extra and the words that make a title another version of a song are one table an
  admin changes in Settings → Vocabulary: add, rename (everything that uses the word follows),
  describe, remove when unused. The words the app is built around (`primary`, `featured`,
  `released`...) are locked.
- **Making tracks of extras goes through the track editor.** Many extras at once, each a draft
  from its YouTube video, edited together like files that didn't import. There are other enhancements
  on unlinked extras and converting extras to tracks too.
- **The app and the server must be the same version.** A server turns away an app of another API
  version or catalog format (426); the desktop app shows an update screen instead of its pages,
  and the phone's version dialog can't be put off.
- **Android:** the equalizer.
- **YouTube** cookies for "confirm you're not a bot": `ACETATE_YTDLP_COOKIES`.
- The user guide is served by the server at `/docs`.

### Changed

- The web interface is gone. The server keeps the page for share links and the page for links to
  tracks, albums and artists. Share links still play in a browser.
- The catalog's ETag is its version, so an unchanged library answers without building anything.
- A secret setting like `ACETATE_SECURE_COOKIES` must be a real boolean; a typo stops the server
  instead of turning it off.
- Thumbnails of videos are only fetched from the platform's image hosts, and a missing one says why.
- One place for sizes, counts and fonts across the apps.

### Removed

- The one-off repair commands `merge-duplicates`, `recheck-duplicates`, `duplicate-albums`,
  `fix-merged-covers`, `measure-covers`, `own-album-covers` and `producers-from-composer`,
  and the endpoints `GET /api/tracks`, `/api/search` and `/api/library/albums`.
- The folder rule that read `Singles` and `Albums` folders as a hint.

### Fixed

- Search ignores punctuation-only words ("Artist - Song") and no longer matches letters scattered
  over a long title.
- A track made from an extra is no longer marked an original file, and can be undone from the
  extra's page.

## 0.1.0 - 2026-10-10

The first public release.

- The server (with Postgres) and its command line, as a Docker image for amd64 and arm64
  at `ghcr.io/allinen/acetate`.
- The desktop app for Linux and Windows, and the Android app.
- Basically everything else too.
- The user guide: https://allinen.github.io/acetate/
