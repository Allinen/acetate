# Review

Press `6`. Review is the workbench for fixing the library.

**Left:** every track with an open *review flag*, each saying why. **Right:** the selected
track's editor, with the cursor already in the first field that needs fixing, plus the
file's name, folder and tags to fix it from.

A row of chips on top filters by kind, with counts; text filters too (the same
[query language](searching.md)). The chips before the track-flag kinds are **Unlinked extras**,
**Nobody uses** (artists and albums nothing refers to anymore), **Duplicate covers** (an A/B
cover comparison and bulk merge/dismiss workbench; keys in [Keys](keys.md)), and **Didn't import**
(files the server refused or failed on, which you can fix as drafts and import), followed by
**Everything** and each review kind.

## Where flags come from

- **Ingest and merges:** *fix later*, *possible duplicate*, *ambiguous artist*, *artist
  merged*.
- **Checks the server runs on every track:** no title, no artists, no album, no cover, and no
  release date (the release-date check ships off by default). A flag is raised when a track
  starts missing one, and settled once it's there again. `acetate review-checks` lists them
  and turns them on or off.
- **Yours:** `flag:note` in the [editor](editing/editor.md).
- **Tools:** *proposal*. A script or a language model suggests changes to a track (a
  field, a whole new version, sources) instead of making them, with where it found them.
- **Lost songs:** *lost song found*. The track has a platform id (the same SoundCloud song,
  say) that a [lost song](editing/artist-page.md#lost-songs) has.

## Proposals

A proposal shows each field it would change, as it is and as proposed, any new version,
status (e.g. *deleted*, when the artist took the song down) or sources, and the pages it
found them on. **Adopt** makes the change, as you, and
settles it. If the track was edited since it was proposed, adopting is refused: change it
by hand in the form below, then reject the proposal. **Reject…** asks why; the tool that
proposed it reads the reason, so it doesn't propose the same thing again.

If a track's status was proposed (e.g. *deleted*), adopting is refused as stale only if the
track's status changed since. A track's single (the album it's alone on) gets the date,
title or artists adopted too, as with any edit.

A credit in a proposal can name the artist instead of giving its id, for a tool that found
who made a track (from its title or description, say) without knowing the artist. The
proposal shows it as *Name (new artist)* when nobody in the library has the name. Adopting it
matches the name as ingest matches a tag's: the artist with that name or alias (any case; a
different case is added as an alias), a new artist if nobody has it, and refused while
several artists have it (credit it by hand then). Proposals adopted together that name the
same newcomer make one artist.

What tools send is described in [Tools and proposals](tools.md).

## Proposals from tools

Tools can also propose changes that aren't about one track. They are listed in one folded
section above the tracks, *Proposals from tools*, newest first. Each row says what adopting
it does, why, the evidence the tool found (links, and the words quoted) and who proposed it.
There are four kinds (artists, albums, accounts, and lost songs):

- **Albums:** sources to add or remove on an album (and secondary-source flags). Needs
  `edit_sources`.

- **Artists:** an edit to an artist: another name it goes by, a new name or disambiguation,
  or another artist that is the same one. **Adopt** makes the edit as you. A merge keeps the
  merged artist's name as an alias, as merging by hand does. A proposed alias that is also
  another artist's name (in any case) says so, since that's usually a duplicate to merge
  instead. A new name or disambiguation is refused if someone has changed that one since it
  was proposed, rather than overwriting their change; new aliases and merges are adopted
  whatever else changed.
  When the artist is merged into another, its open proposals move to that one.
- **Accounts:** whose a platform account is. Either an account is an artist's own, and
  **Adopt** adds it to the artist, or an account the artist holds isn't its own: a label's,
  a collective's, or another artist's. Then **Adopt** moves it to the trash on that artist
  (so ingest doesn't bring it back there) and onto the right artist or a grouping. A
  grouping made for it gets the tracks that came from the account. An account that isn't the
  artist's and belongs nowhere else (a reposter's) is only removed: **Adopt** moves it to the
  trash on the artist, and its tracks stay as they are. An account nobody in the
  library holds yet can be proposed too: adopting it makes the grouping that holds it, so
  its songs go there when ingested. Once a grouping holds an account, ingest puts that
  account's songs in the grouping instead of crediting its name. Adopting an account
  proposal needs the `edit_sources` permission as well.
- **Lost songs:** what a [lost song](#lost-songs) the library lists already lacks: more
  places it was (the artist's own deleted upload, say, or a copy of it still up), and the
  release date and length one of them shows. **Adopt** adds the sources and sets the date and
  length; it is refused as stale when someone has changed that date or length since. A source
  the lost song has already can be proposed to say it's a [secondary source](#secondary-sources).
  Needs `edit_sources` too.

The chips on top show one kind (with counts), and the text filter narrows the list by artist,
lost song title, account or tool. Each row has **Adopt**, and **Reject** with a reason, which
the tool reads before it proposes the same thing again. To answer many at once, mark rows with
the box in front (**Mark all** marks what's shown), then **Adopt marked** or **Reject marked**
(with one reason for all). A proposal that is refused (it no longer fits the library: the
account has moved since) or stale stays, marked, with why in the notice above the list; the
rest leave the list.

## Secondary sources

A source can be marked *secondary*: a copy someone other than the maker posted (a
re-upload, a repost), not where the maker released it. Whoever adds a source says so (an
upload's description, a track edit, or a proposal's sources); naming a source a track or a
lost song has already, with its data, sets the flag there. Not said is not the same as
`false`, which says it's the maker's own. An account can post its own songs and other
people's side by side, so it's said for each source.

## Lost songs

A *lost song found* flag shows the lost song next to the track. **It's this song** gives the
track the lost song's sources it doesn't have yet and takes the lost song off (it's kept, and
its page can bring it back). Anything else worth keeping from it, like images, can be moved
by hand first. **Not this song** settles the flag, and the same pair isn't flagged again.

Lost songs a tool proposed are listed above the tracks, under *Proposed lost songs*. Mark
the ones to answer (the filter narrows the list by title or artist, and **Mark all** marks
what's shown), then **Accept** makes them lost songs and **Take off** takes them off (kept;
each one's page can bring it back). Each one also opens its page, where you can accept it
or take it off alone.

What a tool proposes a lost song lacks is among the
[proposals from tools](#proposals-from-tools).

## Keys

| Key | |
|---|---|
| `Ctrl+Enter` | apply; if nothing is left to fix, mark done and go to the next |
| `Ctrl+↓` / `Ctrl+↑` | next / previous track (even in a field) |
| `j k` / `↓ ↑` | next / previous (outside a field) |
| `Space` | play the track (or pause it) |
| `Shift+Space` | play the alternate version (on a proposal) |
| `u` | skip it |
| `d` (`Ctrl+D` in a text field too) | mark its flags done (the chosen chip's kind, or all) |
| `Ctrl+M` | compare with its possible duplicate, to [merge](editing/merging.md) |
| `c` on the artist | ambiguous artist: credit the next candidate |
| `Ctrl+V` | paste an image: a new cover |
| `Ctrl+V` | in the input field, paste YouTube link or SoundCloud metadata |
| `b` | bulk tools for the marked tracks, else what's shown |

Marking many works as in any track list (`x`, `Shift`, `Ctrl+A`); the editor then changes
all of them.

## Unlinked extras

The **Unlinked extras** chip lists extras that belong to nothing yet (videos imported from
disk, for one). They are marked like tracks are: the box in front, `x`, Ctrl+click,
Shift+click or Shift+↑/↓ for a range, `Ctrl+A` for all shown, `Esc` to clear (the text filter
narrows the list first). Then choose what they belong to (track, album, artist, grouping, or merge into an extra),
type its name and press Enter: every marked extra is linked to it (or merged into it after
previewing what moves), and leaves the list.

The last choice, **make tracks (YouTube)**, is for videos downloaded from YouTube (their
names end with the video's id, `Title [id].mp4`): **Make N tracks…** asks YouTube about
each marked extra once (title, artist, date, thumbnail) and opens the track editor over all
the drafts, as for files that didn't import: what you stage goes on every one, each keeping
its own title and source. Extras that can't be made (no id, a video YouTube can't read, a
file that is a track already) are listed as left out. Applying makes the tracks and takes
the extras off (kept). The line starts with `parse:prefix feat prod` typed, to move
"Artist -", feat. and prod. out of YouTube's titles (Enter, then look at the check). Needs
yt-dlp on the server; YouTube is asked for at most 10 videos a minute per person.

With nothing marked, the extra under the cursor is the one, and its name is typed into the
search for you: click a row (or move to it), check the match, Enter. Enter on a row puts the
cursor in the search, `Esc` takes it out. `i`, "Open" on a row or a double-click goes to the
extra's own page; unlinking is done there.

## Bulk tools

With a chip chosen, `b` (or "Bulk…") acts on the marked tracks, or if none are marked, on
exactly what's shown. It lists everything first; nothing happens before the button. A
marked track it settles (adopted, rejected or marked done) is unmarked; one left open (a
stale proposal) stays marked.

- Any kind but proposals: mark the flags done, with one note.
- Ambiguous artist: credit each name to one of its candidates, on all its tracks at once.
- No album: give each track a single of its own.
- Possible duplicate: merge the pairs whose audio is verified identical.
- Proposal: a row per run of each tool (who proposed them, and the run's id). **Preview**
  says how many would be adopted and how many tracks changed since; **Adopt N** then adopts
  them, each as Adopt does one (those changed since stay open). **Reject N** takes the reason
  typed above the rows; the tool reads it.
