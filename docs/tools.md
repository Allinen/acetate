# Tools and proposals

For people writing scripts against the server (the Python library in `clients/python`,
`acetate_ingest`, is one). A tool that isn't sure of a change doesn't make it: it *proposes*
it, and a person adopts or rejects it on the [Review page](review.md). Nothing changes until
it's adopted. A proposal carries its own `key` (one open proposal per key on the same track,
artist or lost song: sending it again while it's open adds nothing), `agent` (who proposed it:
the tool, and the model if any), an optional `job_id`, a `reason` in a sentence or two and
`evidence`, a list of `{label, url?, finding_id?, quote?}`: where the tool looked, and the
words on the page that say it.

A rejection's reason stays with the proposal. List the settled ones (`resolved=true`) to read
the reasons before proposing again.

Five kinds of proposal exist. Track proposals are review flags; the other four are
stored in a table of their own and share the `/api/proposals` routes.

## Tracks

`POST /api/tracks/edit`: a track's `flags.add` takes
`{"proposal": {key, agent, job_id?, base_revision_id?, patch?, new_variant?, status?, sources?, covers?, albums?, single?, reason?, evidence?}}`
or `{"possible_duplicate": {tracks, reason, agent?, job_id?, evidence?}}`.
A track has at most one open proposal per `key`. A proposal made over a revision
(`base_revision_id`) is refused when adopted if the track has a newer one. A `status` is the
track's own (not a version's), and adopting it is refused as stale only if the track's status
changed since.

`covers` is a list of `{staged, main?}` (a hash from `POST /api/covers/staged`) or
`{copy_of, main?}` (an existing cover's id); `main: true` puts it first as the main cover.
`albums` is a list of `{album_id, disc_number?, track_number?}` or
`{new_album: {title, kind?, release_date?, credits?, sources?}, disc_number?, track_number?}`
(adopting deduplicates `new_album` by source id or matching title + kind + primary artists).
`single: true` makes a single of its own on adopting when the track is on no album.

A credit in `patch.credits` can name the artist, `{"name", "role"}`, for an artist the
library may not have. Adopting it matches the name as ingest matches a tag's (any case),
makes the artist if nobody has it, and is refused while several have it.

A source in `sources` is `{platform, data, secondary_source?}`. `secondary_source` says whether
it is a copy someone other than the maker posted (a re-upload, a repost). Naming a source the
track has already, with its data, sets the flag there. Left out, nothing is said (which is not
the same as `false`, which says it's the maker's own).

Track proposals are listed with `GET /api/review?kind=proposal` (open ones, `resolved=true` for
settled ones, `track=`, paged with `before=<id>` and `limit=`).
`POST /api/review/{id}/adopt` adopts one, and `POST /api/review/adopt`
`{"flag_ids": [...], "preview"?}` adopts up to 1,000, each as if on its own, and answers which
were `adopted`, `stale` (left open: the track changed since), `refused` (`{flag_id, message}`,
left open) and `missing` (not an open proposal the user can see). `POST /api/review/{id}/resolve`
`{"resolution"}` rejects one.

## Artists, albums, accounts and lost songs

`POST /api/proposals`, JSON `{"kind", "on", "proposal": {...}, "preview"?}`:

- `kind` is `artist`, `album`, `account` or `lost_song`;
- `on` is the artist's id for `artist` and `account` (null for an account proposal of change
  `group`), the album's id for `album`, or the lost song's id for `lost_song`;
- `proposal` is the kind's, below. It has those fields and no others.

It answers `{"added", "preview"}`: `added` is false when an open proposal with the same key is
there already. `preview` checks it against the library and keeps nothing. 400 when it doesn't
fit the library (an alias the artist has already, a lost song with nothing new in the
proposal…), and 403 for `account` and `lost_song` proposals without the `edit_sources`
permission, which they need besides `edit_metadata`.

`GET /api/proposals?kind=&resolved=&artist=&lost_song=&platform=&account=&before=&limit=` lists
them, newest first, `limit` (200 by default, at most 1000) at a time; `before=<id>` gives the page
after that id. Open ones, or `resolved=true` for settled ones, which carry their `resolution`: a
rejection's says why. `artist=` is the proposals on that artist, and lost song proposals on lost
songs by it (or by an artist merged into it). `platform=` and `account=` go together. Each is

| field | |
|---|---|
| `id`, `kind` | |
| `artist_id`, `artist_name` | the artist; null for an account nobody holds |
| `extra_id`, `name`, `artists` | a lost song, its title and its artists' names (else null, `[]`) |
| `platform`, `account` | the account of an `account` proposal |
| `proposal` | what the tool sent (a lost song's less what it had already) |
| `was` | what the subject was when proposed: a lost song's date and length, an artist's name and disambiguation, for those the proposal changes |
| `to_name` | the artist or grouping an account's `to` names |
| `merge_from_name`, `also_named` | for artists: the name of `merge_from`, and `[alias, other artist's name]` for each proposed alias that is another artist's name or listed alias (any case) |
| `account_url`, `source_urls` | the account's page, and each lost song source's page (null where the platform has none) |
| `created_at`, `resolved_at`, `resolved_by`, `resolution` | |

`POST /api/proposals/{id}/adopt` (`{"preview"?}`) adopts one as the user and answers what it did:
its `id` and `kind`, and for a lost song `extra_id`, `sources_added`, `facts_changed`; for an
account `grouping_id` and `tracks_added`; for an artist `merged`. 409 (`stale`) when what it
changes was changed since it was proposed, 400 when it no longer fits the library; it stays
open either way. `POST /api/proposals/adopt` `{"ids": [...], "preview"?}` adopts up to 1,000,
each in a transaction of its own, and answers `adopted` (what adopting each did), `stale`
(ids, left open), `refused` (`{id, code, message}`, left open: one the user may not adopt has
`code` `forbidden`) and `missing` (not an open proposal the user can see).

`POST /api/proposals/{id}/resolve` `{"resolution"}` rejects one (the resolution defaults to
"rejected"), and `POST /api/proposals/resolve` `{"ids": [...], "resolution"}` up to 1,000,
answering `resolved` and `missing`.

### Artist

`{key, agent, job_id?, patch: {name?, disambiguation?, aliases_add?, merge_from?}, base?, reason?, evidence?}`

`aliases_add` are names the artist also appears under. `merge_from` is another artist that is
this one: it is merged into it, its name kept as an alias. Adopting is refused as stale when the
name or disambiguation the patch changes was changed since it was proposed (`was` keeps them);
adding aliases and merging overwrite nothing, so other edits since don't matter to them. A tool
that wants any edit since to count gives `base`, the artist revision it worked from. When the
artist is merged into another, its open proposals move to that one (without `base`); one that
the other has already, or that would merge that artist into it, is settled.

### Account

`{key, agent, job_id?, platform, data, change, to?, tracks?, reason?, evidence?}`

`platform` and `data` are the account as an artist's source (`POST /api/artists/{id}/sources`).
`change` is:

- `add`: the account is the artist's own, and becomes its source (or with `on` null and
  `"to": {"new_artist": {name, disambiguation?}}`, creates a new artist for an unheld account);
- `move`: the artist holds the account but it isn't its own. It goes to the trash on the artist,
  and to `to`: `{"artist_id"}`, `{"new_artist": {name, disambiguation?}}`, `{"grouping_id"}` or
  `{"new_grouping": {kind, name}}`, with the `tracks` that came from it if it goes to a grouping;
- `group`: nobody holds the account, and it's a label's, a collective's or another artist's. It goes
  to the grouping `to` (`{"grouping_id"}` or `{"new_grouping"}`), so that ingest puts its songs
  there. Proposed on no artist (`on` null);
- `remove`: the artist holds the account but it isn't its own, and nothing else is to hold it. It
  goes to the trash on the artist. No `to` or `tracks`.

### Lost song

`{key, agent, job_id?, sources?, release_date?, duration_ms?, reason?, evidence?}`

`sources` are track-shaped, `{platform, data, secondary_source?}`: more places the lost song was
(the artist's own deleted upload, say, or a copy of it still up). A source the lost song has
already is left out, unless it says a `secondary_source` the lost song's doesn't have: then it's
kept, and adopting sets the flag there. `release_date` is "2019", "2019-05" or "2019-05-12".
What the lost song has already is left out of what's stored; one with nothing new in it is
refused. One whose source a track or another lost song has is refused (409) with `code`
`already_held` or `already_lost` and that one's `id`: it's a duplicate, to merge. Adopting is
refused as stale if the date or length it changes was changed since.

## Lost songs a tool found

`POST /api/lost-songs/proposed` `{"ids", "accept", "reason"?}` accepts or takes off lost songs
that were created with status `proposed` (`POST /api/lost-songs` with `lost.status: "proposed"`),
up to 1,000 at a time, answering `{"done", "skipped"}` (those that weren't proposed lost songs the
user can see are skipped and left as they are). That is not a proposal in the sense above: the
lost song exists, and a person says whether it stays.
