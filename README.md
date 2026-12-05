<div align="center">

<img src="static/favicon.svg" alt="Tordo" width="128" height="128">

# Tordo

**Your own browsable catalog of films and series linked with [Rucio](https://github.com/ogarcia/rucio)**

*A tidy index of your own catalog — static, local, yours.*

[![Build](https://img.shields.io/github/actions/workflow/status/ogarcia/tordo/container.yml?branch=master&style=for-the-badge&label=build&logo=githubactions&logoColor=white)](https://github.com/ogarcia/tordo/actions/workflows/container.yml)
[![Container image](https://img.shields.io/badge/image-ghcr.io-2496ed?style=for-the-badge&logo=docker&logoColor=white)](https://github.com/ogarcia/tordo/pkgs/container/tordo)
[![License: GPL v3](https://img.shields.io/badge/license-GPL--3.0-8257e6?style=for-the-badge)](LICENSE)
<br>
[![Rust](https://img.shields.io/badge/Rust-static%20binary-e66100?style=for-the-badge&logo=rust&logoColor=white)](#build)
[![SQLite](https://img.shields.io/badge/SQLite-bundled-003b57?style=for-the-badge&logo=sqlite&logoColor=white)](#importing-from-a-rucio-database)
[![TMDB](https://img.shields.io/badge/TMDB-metadata-01b4e4?style=for-the-badge&logo=themoviedatabase&logoColor=white)](https://www.themoviedb.org/)
[![Static HTML](https://img.shields.io/badge/output-static%20HTML-8257e6?style=for-the-badge)](#how-it-works)

[How it works](#how-it-works) · [Build](#build) · [Import](#importing-from-a-rucio-database) · [Container](#container)

**English** · [Español](README.es.md)

</div>

---

Build your own browsable catalog of films and series linked with
[Rucio](https://github.com/ogarcia/rucio). It is a small static-site generator:
you describe each title in a TOML file, it pulls the metadata and cover art from
[TMDB](https://www.themoviedb.org/) and renders a local set of HTML pages you
open in your browser — a tidy index of your own catalog, for your own use.

## How it works

Each entry is a TOML file in `content/` describing its TMDB `type`/`id` and a
flat list of `[[releases]]` (each a set of Rucio links with optional
source/resolution/hdr/codec/language/… metadata that is normalized into display
badges, and its own `date`). The entry's position on the home page is the most
recent of its releases' dates, so adding links resurfaces it as updated. See
[`examples/`](examples/) for a fully documented entry; when `content/` has no
entry those examples are rendered instead, so a fresh checkout still shows a
demo. `content/` is scanned **recursively**, so its layout is free — `tordo
import` files entries under `content/tv/` and `content/movies/`, but flat or any
other arrangement works.

At build time the generator fetches TMDB data (cached under `cache/`) and renders
the home page plus one detail page per entry into `dist/`. The result is plain
static files: open `dist/index.html` in your browser. Search, sorting and
filtering by genre, tag or quality run client-side, so nothing needs a server.
TMDB genres become navigable tag chips automatically and each release's
resolution becomes a quality facet; an entry can add its own editorial `tags` on
top. Tags combine with AND and quality values with OR; facets always AND
together.

## Build

`tordo` has seven commands: `generate` (build the site, the default when none is
given), `import`, `extract`, `merge`, `check-cache`, `repair`, and `consolidate`
(see below). `cargo run` is `cargo run -- generate`:

```sh
export TMDB_READ_TOKEN=...   # TMDB v4 read access token (or TMDB_API_KEY)
cargo run                    # == tordo generate; output in dist/
```

Entries whose TMDB payload is already cached build without a key or network. The
token is free: create a TMDB account and copy your API **Read Access Token** (v4)
from [Settings → API](https://www.themoviedb.org/settings/api) — or use the v3
**API Key** as `TMDB_API_KEY`.

Copy `config.example.toml` to `config.toml` first (see Configuration). Your
catalog — its `config.toml`, `content/` and `cache/` — can live in its own
directory; point the build at it with `CATALOG_DIR` (a catalog can ship its own
link-preview image too, via `og_image`):

```sh
CATALOG_DIR=/path/to/catalog cargo run
```

With no `CATALOG_DIR` the build reads this directory (and falls back to
`config.example.toml` when there is no `config.toml`, rendering the demo). Your
`config.toml`, `content/` and `cache/` describe exactly what is in your catalog —
take care not to share their contents.

## Importing from a Rucio database

`tordo import` reads the `shared_files` table of a Rucio database, groups the
shared video files into works, resolves each against TMDB and writes the matching
`content/<type>-<id>.toml` entries — deduplicating against what is already there:

```sh
export TMDB_READ_TOKEN=...
cargo run -- import          # asks for the database and content directory
```

With no `--db`, the Rucio daemon's own database is used. Useful flags:
`--content DIR`, `--plan` (offline preview), `--dry-run` (query TMDB, write
nothing), `--auto` (skip uncertain matches), `--limit N`; `tordo import --help`
lists them all.

### Hand-off without a TMDB credential

`tordo extract links.json` groups the database into works and writes their links
and release details to one compact file, **offline, no TMDB**. Someone with a
credential then resolves it into entries with `tordo import --from-links-file
links.json` (mutually exclusive with `--db`). Links already in the target catalog
are skipped, so re-importing is safe.

### Hand-off as resolved entries

`tordo import --to-file bundle.json` resolves against TMDB but writes all the
entries to one compact bundle file instead of the content directory. Hand it to a
catalog maintainer, who folds it in with `merge` (below) — no need to share the
catalog itself. Both files are minified JSON, easy to send.

## Merging content

`tordo merge <BASE> <OTHER>` folds entries into `BASE` by link hash: every entry
in `OTHER` is added, and for entries already present only the **new** links are
merged in — nothing is overwritten. `OTHER` is a **content directory or a bundle
file** from `import --to-file`. `BASE` may be empty or not exist yet (it is
created), so a bundle can bootstrap a fresh catalog. Pass `--dry-run` to preview.

```sh
cargo run -- merge content ../other-catalog/content   # another content dir
cargo run -- merge content bundle.json                # a received bundle
cargo run -- merge new-catalog bundle.json            # bootstrap from a bundle
```

## Container

A prebuilt image bundles `tordo` and its assets, so you can run any of its
commands without a Rust toolchain. Mount the catalog at `/catalog`:

```sh
docker run --rm -v "$PWD:/catalog" ghcr.io/ogarcia/tordo          # generate
docker run --rm -v "$PWD:/catalog" ghcr.io/ogarcia/tordo import   # import
```

`generate` reads `/catalog/config.toml`, `/catalog/content/` and `/catalog/cache/`
and writes `/catalog/dist/`. Add `-e TMDB_READ_TOKEN=...` when some entries are
not yet cached.

## TMDB caching

To stay a good API citizen, payloads are cached under `cache/` and reused:

- **Films and finished series** (`Ended`/`Canceled`) are fetched **once** and
  never refreshed automatically.
- **Ongoing series** are refreshed once their cache is older than
  `tmdb_refresh_days` (default 30). The fetch time is stored inside the cached
  JSON (`_fetched_at`), so it survives git checkouts (file mtimes don't).

A refresh that fails (no network/credential) falls back to the cached copy
instead of breaking the build. Two flags force a refresh:

```sh
cargo run -- generate --refresh-live   # re-fetch ongoing series only
cargo run -- generate --refresh-all    # re-fetch everything
```

A fully-cached catalog builds offline, so committing each entry's payload under
`cache/` lets a CI build publish without a credential. `tordo check-cache` lists
entries whose payload is not committed (e.g. one added by a web commit); it is
advisory by default and exits non-zero with `--strict`, to gate a build:

```sh
cargo run -- check-cache            # advisory: list uncached entries
cargo run -- check-cache --strict   # non-zero exit if any are uncached
```

### Repairing dead TMDB ids

A TMDB id can go dead (HTTP 404) when the record is deleted or merged, or when an
entry was filed under the wrong media type. `generate` skips such entries (and
lists them), leaving them uncached. `tordo repair` probes only the uncached
entries — so run `generate` first and this set is just the dead ids — searches
TMDB by the file's title for the current id (trying the other media type too),
and reports candidates. `--fix` applies confident remaps: it rewrites the `id`
(and the `type` when the match is of the other kind) and renames the file to
match, without overwriting an existing entry.

```sh
cargo run -- repair                 # report dead ids and their suggested remap
cargo run -- repair --fix           # apply the confident remaps, then generate
```

### Consolidating split releases

The same rip can end up split across several `[[releases]]` blocks when one
episode's filename is tagged differently from its siblings — missing the
subtitle, audio-language or codec tag the rest carry, or carrying the same tags
in another order — so it dangles in a block of its own. `tordo consolidate`
folds such near-duplicate blocks back together: within a season and container it
clusters blocks whose tags do not conflict (no field holds two different real
values) and whose episodes are disjoint, keeping the metadata of the majority
block (the one with the most episodes) so a lone mis-tag never relabels a whole
season. Genuinely conflicting blocks (e.g. two different audio languages) are
left for manual review, as are blocks that cover the same episodes (a different
rip). It only regroups links, never drops one. Local only, no TMDB.

`import` and `merge` already run this on the entries they write, so a dangling
episode is folded in the same pass — you rarely need the command by hand. Pass
`--no-consolidate` to either to skip it and keep the raw grouping. Use the
command to sweep the whole catalog at once (e.g. after editing entries
directly):

```sh
cargo run -- consolidate            # fold split releases in place
cargo run -- consolidate --dry-run  # preview what would change
```

## Configuration

Copy `config.example.toml` to `config.toml` and set the catalog `title` and the
UI/content `lang` (UI strings live in `i18n/<lang>.toml`). The API key is never
stored in config. Everything else in the file is optional.

## Environment variables

| Variable | Command | Purpose |
|---|---|---|
| `TMDB_READ_TOKEN` | generate, import, repair | TMDB v4 read token (preferred) |
| `TMDB_API_KEY` | generate, import, repair | TMDB v3 API key (alternative) |
| `CATALOG_DIR` | generate, repair, consolidate | directory holding `config.toml`, `content/`, `cache/` (default: current dir) |
| `CATALOG_OUT` | generate | output directory for the built site (default: `dist`) |
| `RUCIOD_DB_PATH` | import | explicit path to the Rucio database |
| `RUCIOD_BASE_DIR` | import | base dir holding `rucio.db` (if `RUCIOD_DB_PATH` is unset) |
| `NO_COLOR` / `FORCE_COLOR` | import, repair, consolidate | disable / force coloured terminal output |

The TMDB credential can also be passed with `--tmdb-token`/`--tmdb-key`, and the
database with `--db`. When no database path is given (neither `--db` nor these
variables), `import` looks for the Rucio daemon's default database. In the
container these are set with `-e NAME=value`.
