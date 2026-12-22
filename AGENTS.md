# Agent Guidelines

## Git & Commits

Commit completed work. Prefer a few complete commits over many small ones.

## Comments & Commit Messages

Commit messages follow conventional commits.
Write code comments and commit messages for a third-party reader, not in direct conversation with the user.

## API_VERSION & CATALOG_FORMAT

After finishing work, check whether `API_VERSION` or `CATALOG_FORMAT` needs a bump or a new release.

Apps and the server must share the same `API_VERSION` and `CATALOG_FORMAT`, and apps only update from published releases. Deploying a server with an unreleased bump locks out every installed app with nothing to update to—so whenever a change bumps either one, release it before (or together with) deploying.

With matching numbers, older apps keep working against a newer server and simply notify the user that an update is available. A bump blocks every older app until it updates, so **only bump when older apps would break against the new server**, never just because they lack or don't display something newer.

Rules:
- **At most once between releases.** If `git diff $(git describe --tags --abbrev=0) -- API_VERSION CATALOG_FORMAT` already shows a bump, older apps are already turned away; do not bump again.
- **`CATALOG_FORMAT`:** Bump only when `GET /api/catalog` changes in a way `clients/core/src/catalog` cannot read: a column added, removed, renamed, or reordered in any `*_COLUMNS` list in `src/db/library.rs` (apps compare column lists exactly), a column's type or meaning changing, or top-level catalog parts changing. Not for other endpoints, new vocabulary words or review kinds, new tables, or anything the catalog does not carry.
- **`API_VERSION`:** Bump only when an app from the last release would break against the new server: an endpoint it calls is removed or moves, its request/response changes in a way the app cannot read, or it starts rejecting what the app sends. Not for new endpoints, new response fields (apps ignore unknown fields), endpoints called only by tools or the Python library, or newer UI features an older app does not show (e.g. a proposal field its Review page ignores). Before bumping, check the last release's client code: `git grep <route> $(git describe --tags --abbrev=0) -- clients`.

## Client UI Guides

When working on UI features, read the matching client guide before adding new components, overlays, or patterns:

- Desktop (`clients/desktop/`): `clients/desktop/AGENTS.md`
- Android (`clients/android/`): `clients/android/AGENTS.md`
