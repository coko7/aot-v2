# 🎄 Advent of Time

An advent-calendar game for December: every day from the 1st to the 25th a new photo unlocks at 06:00 CET,
and players guess the local time it was taken (HH:MM). The closer the guess, the more points.

Rust ([axum](https://github.com/tokio-rs/axum), [askama](https://github.com/askama-rs/askama) templates, SQLite via
[sqlx](https://github.com/launchbadge/sqlx)), server-rendered HTML, a few lines of JS for the countdown.

## Run locally

```console
cargo run                      # http://localhost:7878, data in ./data
cargo test
```

Open `http://localhost:7878`, not `127.0.0.1`: POST requests whose `Origin` differs from `AOT_BASE_URL` are refused.

To play outside December, debug builds accept a fake clock (it keeps ticking from the given instant).
Release builds ignore it:

```console
AOT_FAKE_NOW=2026-12-05T10:00:00Z cargo run
```

Password accounts work without any setup. OAuth needs the `AOT_<PROVIDER>_CLIENT_ID/SECRET` variables (see below).

## Configuration

All configuration comes from environment variables. See [.env.example](.env.example).

| Variable | Default | |
|---|---|---|
| `AOT_BASE_URL` | `http://localhost:7878` | Public URL. Used for OAuth redirects, the CSRF origin check, and `Secure` cookies when https |
| `AOT_LISTEN` | `127.0.0.1:7878` | |
| `AOT_DATA_DIR` | `data` | Holds `aot.db` and `pictures/` |
| `AOT_STATIC_DIR` | `static` | |
| `AOT_{DISCORD,GITHUB,MICROSOFT}_CLIENT_ID` / `_SECRET` | unset | A provider appears on the login page only when both are set |
| `AOT_FAKE_NOW` | unset | Debug builds only |

Edition dates and scoring rules are code, in [src/game.rs](src/game.rs) (`EDITIONS`). Add an entry for each new year.

## Deploy (Docker + Traefik)

```console
cp .env.example .env           # fill in domain, Traefik and OAuth values
mkdir -p data && sudo chown 1000:1000 data
docker compose up -d --build
```

The container joins the external Traefik network named by `TRAEFIK_NETWORK` and gets a router for `AOT_DOMAIN`
with TLS from `TRAEFIK_CERTRESOLVER`.

### OAuth redirect URIs

Register these at each provider (replace the domain):

- Discord: `https://<domain>/auth/oauth2-redirect/discord` (scope `identify`)
- GitHub: `https://<domain>/auth/oauth2-redirect/github` (no scope needed)
- Microsoft: `https://<domain>/auth/oauth2-redirect/microsoft` (scope `User.Read`)

Provider tokens are used once at login to read the user id and are never stored.

## Admin commands

Every admin task is a subcommand of the same binary. On the server, prefix with `docker compose run --rm aot`
(or `cargo run --` locally).

### Pictures

```console
# Reads the answer from EXIF DateTimeOriginal, applies the rotation, shrinks to 1600px wide,
# writes a fresh JPEG with no metadata under a random name.
docker compose run --rm -v ./photos:/photos:ro aot picture import /photos/PXL_20250712_143205123.jpg \
    --day 1 --location "Lisbon, Portugal" --date-hint "July"

# No EXIF time, or the camera clock was wrong? Give the local time yourself:
docker compose run --rm -v ./photos:/photos:ro aot picture import /photos/x.jpg --day 2 --time 14:30

docker compose run --rm aot picture edit --day 1 --location "Somewhere in Portugal"
docker compose run --rm aot picture list
```

The import prints the EXIF time, timezone offset and GPS position (with a map link) so you can check them.
A day whose picture is not imported yet shows "coming soon" once unlocked. Replacing a picture, or changing an
answer, is refused once players have guessed it (`picture edit --time ... --force` overrides).

### Users

```console
docker compose run --rm aot user list
docker compose run --rm aot user hide <name>        # unhide <name>
docker compose run --rm aot user rename <name> <new-name>
docker compose run --rm aot user reset-password <name>   # prints a new random password
```

### Backup

```console
docker compose run --rm aot backup /data/backups/aot-$(date +%F).db
```

Writes a consistent snapshot while the server keeps running. Schedule it with cron.

## Adding a language

1. Copy `locales/en.toml` to `locales/<lang>.toml` and translate it. A test fails if a key is missing.
2. Add the file to `CATALOG_SOURCES` in [src/i18n.rs](src/i18n.rs).
3. Add `templates/about_<lang>.html` and a branch for it in `templates/about.html`.

The language is picked from the browser's `Accept-Language` header, falling back to English.

## License

MIT. The bundled [0xProto](https://github.com/0xType/0xProto) Nerd Font has its own license in `static/fonts/`.
