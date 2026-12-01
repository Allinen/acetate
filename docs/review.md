# Review

Press `6`. Review is the workbench for fixing the library.

**Left:** every track with an open *review flag*, each saying why. **Right:** the selected
track's editor, with the cursor already in the first field that needs fixing, plus the
file's name, folder and tags to fix it from.

A row of chips on top filters by kind, with counts; text filters too (the same
[query language](searching.md)). The first chip, **Didn't import**, shows files the server
refused or failed on, which you can fix as drafts and import.

## Where flags come from

- **Ingest and merges:** *fix later*, *possible duplicate*, *ambiguous artist*, *artist
  merged*.
- **Checks the server runs on every track:** no title, no artists, no album, no cover, no
  release date. A flag is raised when a track starts missing one, and settled once it's
  there again. `acetate review-checks` lists them and turns them on or off.
- **Yours:** `flag:note` in the [editor](editing/editor.md).
- **Tools:** *proposal*. A script or a language model suggests changes to a track (a
  field, a whole new version, sources) instead of making them, with where it found them.
- **Lost songs:** *lost song found*. The track has a platform id (the same SoundCloud song,
  say) that a [lost song](editing/artist-page.md#lost-songs) has.
- **Reposts:** *reposted*. Ingest put the track in a reposter's or a label's grouping: the
  file came from their account, so nobody is credited as them, and who made the song is for
  you (or a tool's proposal) to say. Settled once the track's credits are edited.

## Proposals

A proposal shows each field it would change, as it is and as proposed, any new version,
status (e.g. *deleted*, when the artist took the song down) or sources, and the pages it
found them on. **Adopt** makes the change, as you, and
settles it. If the track was edited since it was proposed, adopting is refused: change it
by hand in the form below, then reject the proposal. **Reject…** asks why; the tool that
proposed it reads the reason, so it doesn't propose the same thing again.

Tools send them through `POST /api/tracks/edit`: a track's `flags.add` takes
`{"proposal": {key, agent, job_id?, base_revision_id?, patch?, new_variant?, status?, sources?, evidence?}}`.
A track has at most one open proposal per `key`. A `status` is the track's own (not a
version's), and adopting it is refused as stale only if the track's status changed since. `POST /api/review/{id}/adopt` adopts one;
`POST /api/review/adopt` `{"flag_ids": [...], "preview"?}` adopts up to 1,000, each as if on
its own, and answers which were `adopted`, `stale` (left open), `refused` and `missing`. A
track's single (the album it's alone on) gets the date, title or artists adopted too, as with
any edit.

A credit in a `patch` can name the artist instead of giving its id, `{"name", "role"}`, for
a tool that found who made a track (a reposted one's title, say) without knowing the
artist. The proposal shows it as *Name (new artist)* when nobody in the library has the
name. Adopting it matches the name as ingest matches a tag's: the artist with that name or
alias (any case; a different case is added as an alias), a new artist if nobody has it,
and refused while several artists have it (credit it by hand then). Proposals adopted
together that name the same newcomer make one artist.

## Accounts

A tool can also propose whose a platform account is. These are listed above the tracks,
under *Proposed accounts*. Either an account is an artist's own, and **Adopt** adds it to
the artist, or an account the artist holds isn't its own: a reposter's, a label's, a
collective's, or another artist's. Then **Adopt** moves it to the trash on that artist (so
ingest doesn't bring it back there) and onto the right artist or a grouping. A grouping
made for it gets the tracks that came from the account. Each proposal says why, with what
the tool found. **Reject** takes a reason, which the tool reads before it proposes about
that account again. **Adopt all** adopts every one shown; one that no longer fits (the
account has moved since) stays, with why.

Once a reposter's or a label's grouping holds an account, ingest puts that account's songs
in the grouping instead of crediting its name, and flags them *reposted*.

Tools send them to `POST /api/artists/{id}/account-proposals`
`{"proposal": {key, agent, job_id?, platform, data, change: "add" | "move", to?, tracks?, reason, evidence?}, "preview"?}`.
For a move, `to` is `{"artist_id"}`, `{"grouping_id"}` or `{"new_grouping": {kind, name}}`.
An account nobody in the library holds yet (a reposter's, judged from its uploads) is
proposed on no artist, to `POST /api/account-proposals`, with `change: "group"` and `to`
a grouping: adopting it puts the account there, so its songs are flagged when ingested.

## Artists

A tool can propose an edit to an artist: another name it goes by, a new name or
disambiguation, or another artist that is the same one. They are listed above the tracks,
under *Proposed artist edits*. **Adopt** makes the edit as you. A merge keeps the merged
artist's name as an alias, as merging by hand does. A proposed alias that is also another
artist's name says so, since that's usually a duplicate to merge instead. **Reject** takes a
reason, which the tool reads before it proposes about the artist again. If the artist was
edited since a proposal that gave its `base` revision, adopting is refused and the proposal
stays.

Tools send them to `POST /api/artists/{id}/proposals`
`{"proposal": {key, agent, job_id?, patch: {name?, disambiguation?, aliases_add?, merge_from?}, base?, reason, evidence?}, "preview"?}`;
`GET /api/artist-proposals` lists them, `POST /api/artist-proposals/{id}/adopt` and
`/resolve` settle one, and `POST /api/artist-proposals/adopt` `{"ids": [...]}` adopts up to
500, each on its own.

## Secondary sources

A source can be marked *secondary*: a copy someone other than the maker posted (a
re-upload, a repost), not where the maker released it. Whoever adds a source says so
(`"secondary_source": true` on a source in an upload's description or a track edit, or on
a proposal's `sources`); naming a source a track has already, with its data, sets the flag
there. Not said is not the same as `false`, which says it's the maker's own. An account can
post its own songs and other people's side by side, so it's said for each source.
An artist has at most one open proposal per `key`. `GET /api/account-proposals`
(`?resolved=true`, `&artist=`, `&platform=&account=`) lists them,
`POST /api/account-proposals/{id}/adopt` and `POST /api/account-proposals/adopt`
`{"ids": [...]}` adopt them, and `POST /api/account-proposals/{id}/resolve`
`{"resolution"}` rejects one.

## Lost songs

A *lost song found* flag shows the lost song next to the track. **It's this song** gives the
track the lost song's sources it doesn't have yet and takes the lost song off (it's kept, and
its page can bring it back). Anything else worth keeping from it, like images, can be moved
by hand first. **Not this song** settles the flag, and the same pair isn't flagged again.
(`POST /api/review/{id}/found` does the first.)

Lost songs a tool proposed are listed above the tracks, under *Proposed lost songs*. Mark
the ones to answer (the filter narrows the list by title or artist, and **Mark all** marks
what's shown), then **Accept** makes them lost songs and **Take off** takes them off (kept;
each one's page can bring it back). Each one also opens its page, where you can accept it
or take it off alone. (`POST /api/lost-songs/proposed`, with `{"ids", "accept"}`, does the
same for up to 1,000 at a time.)

A tool can also propose what a lost song the library lists already lacks: more places it
was (the artist's own deleted upload, say, or a copy of it still up), and the release date
and length one of them shows. These are listed above the tracks, under *Lost song
proposals*, each with the sources it adds, the date and length as they are and would be,
and why. **Adopt** adds them to the lost song; it's refused, and the proposal stays, when
someone has changed that date or length since. **Reject** takes a reason, which the tool
reads before it proposes about that lost song again. **Adopt all** adopts every one shown.

Tools send them to `POST /api/lost-songs/{id}/proposals`
`{"proposal": {key, agent, job_id?, sources?, release_date?, duration_ms?, reason, evidence?}, "preview"?}`.
What the lost song has already is left out of what's stored, and one with nothing new in
it is refused. One whose source a track or another lost song has is refused (409) with
`already_held` or `already_lost` and that one's `id`: it's a duplicate, to merge. A lost
song has at most one open proposal per `key`. `GET /api/lost-song-proposals`
(`?resolved=true`, `&artist=`, `&lost_song=`) lists them, with the lost song's `name`,
`artists`, and `facts_was` (the date and length when it was proposed);
`POST /api/lost-song-proposals/{id}/adopt` and `POST /api/lost-song-proposals/adopt`
`{"ids": [...]}` adopt them, and `POST /api/lost-song-proposals/{id}/resolve`
`{"resolution"}` rejects one.

## Keys

| Key | |
|---|---|
| `Ctrl+Enter` | apply; if nothing is left to fix, mark done and go to the next |
| `Ctrl+↓` / `Ctrl+↑` | next / previous track (even in a field) |
| `j k` / `↓ ↑` | next / previous (outside a field) |
| `Space` | play the track |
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
narrows the list first). Then choose what they belong to (track, album, artist or grouping),
type its name and press Enter: every marked extra is linked to it, and leaves the list.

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
- Possible duplicate: merge the pairs with the same title and about the same length.
- Proposal: a row per run of each tool (who proposed them, and the run's id). **Preview**
  says how many would be adopted and how many tracks changed since; **Adopt N** then adopts
  them, each as Adopt does one (those changed since stay open). **Reject N** takes the reason
  typed above the rows; the tool reads it.
