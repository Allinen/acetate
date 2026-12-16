# Searching and filtering

The same query language is used in the `/` filter on any list and in the `Ctrl+K` palette.

| Query | Finds |
|:--|:--|
| `words` | anywhere in title, artists or album |
| `artist:lil quill` | only in that field (no quotes needed) |
| `album:…`, `title:…` | likewise |
| `year:2019` | released that year |
| `genre:…`, `status:demo` | genre, status |
| `format:flac` | file format |
| `flag:cover` | tracks with that kind of [review flag](review.md) |
| `kind:ep` | album kind |
| `disc:2`, `track:5` | disc and track number |
| `starred:yes`, `rating:>=4`, `plays:0` | your stars, ratings, and play counts |
| `playlist:Chill` | tracks in a playlist |
| `sort:year desc`, `sort:random` | override the list's sort order |

Field names can be shortened to any start: `art:`, `al:`, `st:`. A value runs until the
next field; quote one that has a field name in it: `title:"one no:two"`.

Use `=` instead of `:` for an exact match (`artist=Jo`, `title=Home`, `bitrate=192`), and
prefix a key with `-` to exclude matches (`-genre:rap`, `-artist=Jo`, `-og`). Repeating a
plain word requires it to appear at least that many times (`artist artist`).

On desktop list filters, typing a `key:` value opens a suggestion dropdown (`↑`/`↓` to move,
`Tab`/`Enter` or click to pick, `Esc` to close). Picking an artist, album, grouping, or
playlist pins its ID and switches `:` to `=`, so two artists with the same name stay distinct.
Track-only keys (`genre:`, `format:`, `starred:`, `rating:`, `plays:`, `playlist:`, `sort:`, …)
apply on track lists; Albums and Artists filters only suggest the keys that apply to them.

Every key (bitrate, sample rate, original files, sources…), generated from the app:
[Commands](commands.md).

Searching uses the catalog on your computer, so it is instant and works offline.
