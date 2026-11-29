# The artist page

An artist's page has a **commandline** under its header. It speaks the same language as the
[track editor](editor.md) and [search](../searching.md): `key:value`, with `|` between
commands. It has the cursor when the page opens, and `/` gets back to it. It works in listen
mode too, for moving around and filtering; in edit mode it changes the artist as well.
`Alt+E` (or the word `edit`) turns edit mode on or off without leaving it.

While you type, the choices appear under the commandline. `↑`/`↓` choose, `Tab` takes the choice
and leaves a space, after which the list shows what can follow (a command's arguments, in any
order), and `Enter` takes it and does the command. Plain words find things by name: `rel` finds
Releases, `merge` finds *Merge into another artist…*. If you're not sure what's there, type
a word.

## Moving around and filtering

```
alias:Zee
og:yes | tracks
tracks:year:2019
```

- `alias:Name` turns that name's chip on or off: the same chips as under the artist's name.
  Several can be on at once. The page follows while you type, and `Enter` keeps it.
  `alias:all` goes back to all names.
- `og:yes` / `og:no` turns the *Original files* chip on or off.
- `releases`, `tracks`, `featured`, `produced`, `extras` show that section on its own.
  `tracks:words` also fills in its filter. `Esc` goes back to the whole page.
- `sources`, `notes` and `history` open that part of the page and scroll to it. A folded
  part that's already open is closed instead, and the list says which it will do.
- Releases on their own are a grid: arrows or `hjkl` move, `Enter` opens one, `Shift+Enter`
  or `Ctrl+Enter` plays it.

Every key, what it takes and what can follow it, generated from the app: [Commands](../commands.md).

## Changing the artist (edit mode)

Changes are staged as chips under the commandline. `Ctrl+Enter` saves them all, and `Backspace` on
an empty commandline takes the last one back to edit. Outside edit mode they aren't suggested, and
if you type one anyway it tells you why it can't be done.

- `alias:New name` adds another name the artist can be credited as. Under `alias:` the list
  shows the names to filter by first, then *New name*, exactly as typed. A name that
  differs only in case is a different name.
- `-alias:Name` takes a name off. The server is asked first where it's still credited. If
  it's credited anywhere, it isn't staged; the credits are listed as links, so you can
  change them first. Add `recredit:yes` (`-alias:Name recredit:yes`) to go straight on from
  the check, or use the button, *Credit those tracks another way…*, which opens *Credited as…* with that
  name's credits already chosen: say what they become (`as:own`, `as:Other name`, or
  `to:Another artist`), look at what it would change, and `Ctrl+Enter` does it. Then
  `-alias:Name` works.
- `name:` renames it. `disambiguation:US rapper` says what tells it apart from other
  artists with the same name (`-disambiguation` clears it). `why:` is kept in the artist's
  [history](history.md) with a change to its names or what tells it apart; on its own
  there's nothing to save, and saving says so.
- `source:<link>`, `source:custom vk, their page`, or `source:soundcloud
  artist_permalinks:…` adds a source, the same way as in the track editor. `-source:2`
  puts the second one in the trash (the edit panel numbers them). A SoundCloud account's
  link gives only its permalink, not its id: a tool finds the id later and gives it to the
  same source (`GET /api/sources/accounts/without-id?platform=soundcloud` lists those
  without one, and `POST /api/artists/{id}/sources` with the source's `source_id` and data
  with the id gives it one). An id, once there, doesn't change.
- `extra:Name` makes an extra, changes one of the artist's, or links one from the library.
  Its arguments:
  - `kind:vocals`
  - `file:/path/to/file.wav`: `Tab` completes paths. `file:paste` uses the files you copied
    in a file manager; `file:choose` opens the file dialog. Both put the paths in the commandline,
    so you see what will be uploaded.
  - `description:…`, `source:…` (where it came from)
  - `visibility:everyone`, `visibility:artist`, or `visibility:Group A, Group B`

  `-extra:Name` takes it off this artist. The extra itself stays, along with anything else
  it's linked to.
- `note:Title` opens the note editor: the note with that title, or a new one. `note:paste`
  lists the text files you copied, one note each, and `Ctrl+Enter` makes them. `-note:Title`
  takes a note off (it's kept; *Taken off* brings it back).

The artist's own changes (names, rename, disambiguation) are saved as one revision, through
its form. Sources, extras and notes are saved one by one. If one of them fails, it stays
staged and says why, and the rest are still saved.

## Notes

The note editor opens with the cursor in the text. `Ctrl+Enter` saves the note. `Esc`
leaves the text; `Esc` again asks, and a third time throws the note away.

## Lost songs

A **lost song** is a song of the artist's whose audio the library doesn't have: an upload
that was deleted, something only ever played live, a song that only survives as a snippet.
The *Lost songs* section lists them, after the tracks. In edit mode, **New lost song…**
makes one with a title (and, if you know them, the artists as it was credited and a date),
then opens its page.

A lost song is an extra (of kind *lost song*), so its page works like an extra's. Whatever is
left of it goes in as its files: cover art, screenshots of posts, a snippet. On top of that it has:

- **A status:** *lost*, *only a snippet* (a snippet or preview is among its files), or
  *proposed*. A proposed lost song was suggested by a tool, and its page asks you to
  **Accept** it or **Take it off**.
- **What is known:** the artists as it was credited ("A ft. B"), a date (`2019`, `2019-05`
  or `2019-05-12`) and a length.
- **Where it was:** sources, shaped like a track's (the SoundCloud upload that was deleted,
  say). A lost song with sources stays a lost song.

When a track turns up with one of a lost song's platform ids (it's imported, or the id is
added to it, or the other way round), the track gets a *lost song found* flag on the
[Review](../review.md) page.

Tools make them through `POST /api/lost-songs` (`{name, artist_ids, lost: {status,
artists_shown?, release_date?, duration_ms?}, description?, sources?, preview?}`). It's
refused (409) if a track already has one of its platform ids (`already_held`) or another lost
song does (`already_lost`), and the answer gives the `id` of whichever has it.
`GET /api/lost-songs?artist=&status=` lists them, and `POST /api/lookup/sources` finds them
as `{"kind": "lost_song"}`. A tool that finds more of a lost song it lists (another upload of
it, its date) proposes it for the [Review](../review.md#lost-songs) page
(`POST /api/lost-songs/{id}/proposals`).
