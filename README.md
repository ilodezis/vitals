<p align="center"><img src="web/static/icons/icon-192.png" width="64" height="64" alt=""></p>
<h1 align="center">Vitals</h1>
<p align="center">A self-hosted health journal for one person</p>
<p align="center">
  <a href="#install">Install</a> · <a href="#mcp">MCP</a> · <a href="docs/SQLITE.md">Migration &amp; backups</a> · <a href="docs/README.ru.md">Русский</a>
</p>

I built Vitals because my sleep was in Garmin, my workouts were in Hevy, and my blood tests were in a folder of PDFs. Even a simple question like “How did I sleep after my last five workouts?” meant lining up dates by hand.

Vitals puts those records on the same timeline. Plot resting heart rate against training days, mark when you started a supplement, or open a lab result next to your notes from that week.

![Vitals dashboard walkthrough](gifs/dashboard_en.gif)

[Watch the walkthrough](https://github.com/user-attachments/assets/171de17f-538b-4395-a9b6-656670380811)

## What you can track

| Area | Details |
| --- | --- |
| Training and recovery | Garmin sleep stages, HRV, stress and Body Battery, Hevy sets and reps, meals and macro targets |
| Weight and body composition | Seven-day trends, progress photos and InBody or MedAss scans. Manual entries and scans take priority over Garmin readings for the same day. |
| Labs and routines | Blood tests, doctors' reports with their scans, VCF imports, supplements, skincare photos, GLP-1 injection sites and HRT logs |
| Daily context | Notes from Telegram and bedroom CO₂, temperature and humidity from an optional [ESP32 station](firmware/environment-station/README.md) |

Turn off unused modules in Settings. To share a subset of your records with a clinician, create a password-protected snapshot or download a standalone HTML report.

## Install

One Docker container runs the Rust server, the React app and scheduled jobs. SQLite stores the data on local disk. The interface is available in English and Russian.

> **Existing PostgreSQL installation?** Read the [migration guide](docs/SQLITE.md) before changing containers. The previous Python, PostgreSQL and Redis stack lives on [the legacy branch](https://github.com/ilodezis/vitals/tree/legacy/python-postgres-redis).

On Linux (AMD64 or ARM64), install Docker with Compose, curl, OpenSSL and `htpasswd` (`apache2-utils` on Debian and Ubuntu). Start in a new directory.

```sh
umask 077
mkdir vitals && cd vitals
release=https://github.com/ilodezis/vitals/releases/download/v1.0.0
curl -fLsS "$release/compose.yaml" -o compose.yaml
curl -fLsS "$release/env.example" -o .env
mkdir -p data/db backups/sqlite web/static/uploads
```

Generate two separate secrets and a password hash. The last command prompts for a password.

```sh
openssl rand -hex 48
openssl rand -hex 48
htpasswd -nBC 12 owner | cut -d: -f2
```

Edit `.env`. Put the first secret in `VITALS_SESSION_SECRET` and the second in `VITALS_MCP_CLIENT_SECRET`. Set `VITALS_AUTH_PASSWORD_HASH` to the entire hash in single quotes and keep `VITALS_AUTH_USERNAME=owner`. Set `VITALS_TIMEZONE` to your IANA zone. For local HTTP only, set `VITALS_COOKIE_SECURE=false`. Leave it enabled for HTTPS.

The published image runs as UID and GID 1000. If you already own the files as 1000:1000, skip the first line.

```sh
sudo chown 1000:1000 .env data/db backups/sqlite web/static/uploads
docker compose up -d --wait
curl -fsS http://127.0.0.1:8000/health
```

Open [Vitals](http://127.0.0.1:8000) on the host. Compose binds to loopback. For remote access, use an SSH tunnel or an HTTPS reverse proxy. Set `VITALS_PUBLIC_ORIGIN` to the exact HTTPS origin to enable passkeys.

<details>
<summary>Verify the image signature with Cosign</summary>

```sh
cosign verify ghcr.io/ilodezis/vitals:1.0.0 \
  --certificate-identity 'https://github.com/ilodezis/vitals/.github/workflows/ci.yml@refs/heads/master' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

Each [release](https://github.com/ilodezis/vitals/releases/latest) includes the image digest and an SPDX inventory for each architecture.
</details>

## MCP

Connect a client to `https://<your-host>/mcp/` using the client ID and secret in [the environment template](.env.example). For a local client without OAuth, set `VITALS_MCP_AGENT_TOKEN` to a separate random token of at least 32 characters and send it as a Bearer token.

Try asking “Compare my sleep on training and rest days last month.” The [49 tools](rust/vitals-mcp/src/assets/tools.json) also let clients write records, delete entries and change settings. Only connect clients you trust.

![Asking an MCP client about health records](gifs/MCP_en.gif)

## Data and backups

The server stores health records in `data/db/vitals.db` and short-lived state in `runtime.db`. The historical `VITALS_REDIS_URL` setting now points to that second SQLite file. The built-in Garmin client keeps its login session in a Docker volume. Jiff handles local dates and time zones.

If you enable AI parsing or reports, Vitals sends relevant data to the configured model provider through OpenRouter. An MCP client can also pass records to its model provider. Review [integrations](.env.example) before connecting them.

Daily backups in `backups/sqlite/` include uploads and the Garmin session. Save `.env` separately. Before upgrading, [verify a backup](docs/SQLITE.md#daily-snapshots-and-recovery), download the new release’s Compose file and keep your existing `.env` and storage directories. Run `docker compose up -d --wait` in the same directory.

## Development

See [local setup and tests](CONTRIBUTING.md), [architecture](rust/ARCHITECTURE.md), [security](SECURITY.md) and [release notes](CHANGELOG.md).

## Support

[CloudTips](https://pay.cloudtips.ru/p/5bb82648) · [Ko-fi](https://ko-fi.com/ilodezis)

<details>
<summary>USDT</summary>

- TRC-20 · `TV6bMburcEjgkinkZBvt9DonkyiaP7TqHG`
- Arbitrum One · `0x3eac15f5d07bba100d4038cad603e420a84753bb`
</details>

[Elastic License 2.0](LICENSE) · [Notice](NOTICE)
