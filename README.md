# ntfy-dashboard

An at-a-glance meal picker for [Nice To Fit You](https://ntfy.pl). It replaces the app's swipe-through
menu with one screen per day: 5 meal rows, each showing every dish you can choose. Click a tile to
pick that dish. When all 5 meals of a day are picked, it moves on to the next open day.

Rust (axum) backend that talks to the NTFY API. Plain HTML/CSS/JS frontend, embedded in the binary.

![Kitchen screen: today's meals](docs/screenshots/kitchen-today.webp)

| Planner | History |
|---|---|
| ![Planner: one row per meal, every option visible](docs/screenshots/planner.webp) | ![History: daily totals, averages and full details of every meal](docs/screenshots/history.webp) |

The screenshots use dishes from NTFY's public menu; ratings, orders and diet names are made up.

## Development

With Nix, `nix develop` gives a shell with Rust, clippy, rustfmt, rust-analyzer, sqlite and
cargo-watch (pinned to nixos-26.05, the same as the package build). Without Nix, any Rust ≥ 1.89
with a C compiler works (SQLite is built in).

```sh
nix develop
NTFY_EMAIL=… NTFY_PASSWORD=… cargo run   # http://127.0.0.1:8080 (or put them in .env)
cargo test
cargo watch -x run
```

Build or run the release package directly:

```sh
nix build                  # ./result/bin/ntfy-dashboard
NTFY_EMAIL=… NTFY_PASSWORD=… nix run .
```

Options (environment variables, or `.env`; see `.env.example`):
- `NTFY_BIND` sets the listen address (default `127.0.0.1:8080`).
- `NTFY_HOSTNAME` is the name clients use to reach the dashboard (default `ntfy.yauhen.io`; NixOS
  option `hostName`). `/mcp` accepts browser requests from it, and absolute URLs use it when a
  request has no `Host` header.
- `NTFY_EMAIL` and `NTFY_PASSWORD`, or `NTFY_CREDENTIALS_FILE` (a file holding `email:password`), or the
  systemd credential `ntfy-credentials`: the NTFY account. Required.
- `NTFY_READONLY=1` shows your real plan but refuses to send changes to NTFY.
- `NTFY_DATA_DIR` sets where the per-account archives `ntfy-<user id>.db` live (default `.`).
- `NTFY_IMAGE_CACHE` sets the photo cache directory (default `./cache/images`).

## NixOS

The flake exports `nixosModules.default`. `nix/module.nix` also works on its own for configs that
aren't flakes. It runs the server as the `ntfy-dashboard` system user, keeps archives and photos in
`/var/lib/ntfy-dashboard`, and applies systemd sandboxing.

```nix
# flake.nix of your system
inputs.ntfy-dashboard.url = "github:OmoYauhen/ntfy-dashboard";
# in the host's modules
imports = [ inputs.ntfy-dashboard.nixosModules.default ];

# or, without flakes: the module from a release tag, plus that release's prebuilt binary
let
  version = "0.1.1";
  src = builtins.fetchTarball {
    url = "https://github.com/OmoYauhen/ntfy-dashboard/archive/v${version}.tar.gz";
    sha256 = "…";
  };
in {
  imports = [ "${src}/nix/module.nix" ];
  services.ntfy-dashboard.package = pkgs.stdenvNoCC.mkDerivation {
    pname = "ntfy-dashboard";
    inherit version;
    src = pkgs.fetchurl {
      url = "https://github.com/OmoYauhen/ntfy-dashboard/releases/download/v${version}/ntfy-dashboard-v${version}-x86_64-unknown-linux-musl";
      hash = "sha256-…";
    };
    dontUnpack = true;
    installPhase = "install -Dm755 $src $out/bin/ntfy-dashboard";
    meta.mainProgram = "ntfy-dashboard";
  };
}

services.ntfy-dashboard = {
  enable = true;
  port = 8440;                 # listens on 127.0.0.1 only
  credentialsFile = ./secrets/ntfy-dashboard.cred;
};
```

`credentialsFile` is a `systemd-creds` blob holding `email:password`. Create it on the machine that
runs the service; with `--with-key=tpm2` only that machine's TPM can decrypt it, so the blob is safe in
git and in the Nix store. In fish:

```fish
read -P 'NTFY email: ' email; read -s -P 'NTFY password: ' pw
printf '%s:%s' $email $pw | sudo systemd-creds encrypt --with-key=tpm2 --name=ntfy-credentials - ntfy-dashboard.cred
set -e pw
```

systemd decrypts it at start into a memory-only directory that only the service can read. For a
plain file from agenix or sops-nix instead, set `encryptedCredentials = false` and point
`credentialsFile` at its runtime path (a string, so it isn't copied into the store).

Without `package`, the module compiles the server from source with the host's nixpkgs.

## Releases

Every merge to `main` runs the tests, builds a fully static musl binary (the web UI is embedded),
checks that it starts (it must refuse to run without credentials) and publishes it as a GitHub
Release with the next patch version (`.github/workflows/release.yml`). The binary runs on any x86_64
Linux, NixOS included, with no dependencies.

It runs at <http://ntfy.yauhen.io> (the default `hostName`): the NixOS module on a machine in a Tailscale tailnet, with nginx
in front of it and a DNS name that resolves to that machine's tailnet address, so only the tailnet
can reach the dashboard.

## Access

There is no login screen. The server logs in to NTFY with the configured credentials at startup,
retrying until it works, and stays logged in. Retries come every minute after network errors, but
only every 30 minutes if NTFY rejects the password, so a wrong password can't get the account
locked. Until it's connected, the header shows the reason.

Because anyone who can reach the dashboard can see and change your plan, it must only be
reachable from a private network. The module listens on `127.0.0.1` by default.

## Planner

![Dish details from the ⓘ button](docs/screenshots/planner-details.webp)

- The top strip lists upcoming days with how many meals are picked (`3/5`); locked days are dimmed.
  Days whose menu isn't published yet are left out, except the last delivery day (dashed, "last day"),
  so you can see how far the paid plan goes.
- Meal rows go main meals first: Śniadanie, Obiad, Kolacja, then the smaller ones (II Śniadanie,
  Podwieczorek, Przekąska). The kitchen screen uses the same order everywhere.
- A solid green tile is your choice. A dashed tile is the caterer's default, which you haven't confirmed.
- The meal name sits above its row of tiles. Tiles go in three groups with a gap between them: dishes
  you had before (best rated by you first, then most often had), the other dishes, and dishes you marked
  "not interested" (grayed out).
- **Not interested** in the details card marks a dish (in every calorie size, on every day) so it moves to
  the grayed group; **Interested again** undoes it. The mark is kept in the local archive, not sent to NTFY.
- Tiles show NTFY's community rating (★). Dishes you had before (from your archive, any calorie size) get an
  amber frame and a `had 2×` badge.
- The ⓘ button on a tile opens it as a bigger card (animated, with a slow photo pan) showing everything:
  composition, allergens, all nutrients, weight, tags. Close it with ×, Esc or a click outside.
- Keyboard: `1`–`9` picks a dish in the highlighted meal and moves to the next one, `Enter` keeps the
  current dish, `↑`/`↓` changes the meal, `←`/`→` changes the day.
- **Keep the rest** confirms the current dish for every meal you haven't chosen yet.
- When all meals of a day are chosen, it moves on to the next open day.
- Each day shows how long it can still be changed (`locks in 2d 5h`). Under 24 hours the time also
  appears in the day strip, in amber. A day locks on screen the moment its deadline passes.
- Days whose menu was published since you last looked get a green dot. The page reloads the plan
  every 15 minutes (and when you come back to the tab), and tells you about newly published menus.
- Switching days is instant. The server downloads every dish photo into a local cache after each
  hourly sync (about 100 MB for a month of menus), and the browser preloads them, nearest days first.

Every change is checked against NTFY's reply and logged in the archive.

## History

NTFY's API only returns deliveries from about three days back, so the dashboard archives everything
it sees into SQLite (`ntfy-<user id>.db`, one file per account): every meal with the full raw API JSON, all dishes with
composition and nutrients, your ratings and comments, prices, diets, orders, and a log of the
choices you made here. It syncs at startup, every hour, whenever the planner loads, and on
**Sync now**. Keep it running, or at least start it every couple of days, so no day is missed.

`/history` shows per-day totals, averages, your most-eaten dishes and your orders.
`/api/export.csv` gives one row per meal with every nutrient; `/api/export.json` dumps the whole archive.

## Kitchen screen

`/dashboard` is a kiosk page for a landscape touch screen that shows it fullscreen all day (built for
a 17" Android panel). It's light (high contrast suits budget panels), photo-led and touch-sized, scales to
any 16:9 resolution, and never scrolls except in the rating list.

- **Today**: breakfast, lunch and dinner as three large photo columns. The smaller meals (second
  breakfast or afternoon snack, then the snack) are stacked in a narrower fourth column, set slightly
  apart. The next meal by time of day gets a gold frame and "UP NEXT", and meals already past are faded.
  When nothing is delivered today, it shows the next delivery instead. The top bar shows the clock, the day's
  kcal and macros, and when the archive last synced.
- **Upcoming**: the next delivery days with a published menu, a column each, flagging days whose choice
  locks within 48 hours. The last delivery day comes last, marked "Last paid day", even before its menu
  is out.
- **Rate**: recent delivered meals. One tap on a star rates a meal in NTFY. **＋ Comment** adds one-tap
  Polish phrases (*Pyszne!*, *Za słone*, …) or free text. The tab badge counts meals still waiting for
  a rating while NTFY's rating window is open.
- Tapping any meal opens its photo, nutrition, allergens and ingredients.
- It goes back to Today after 2 minutes without touch and reloads every 5 minutes. It never dims
  itself; screen brightness and sleep are left to the tablet.

| Upcoming | Rate | Details |
|---|---|---|
| ![Upcoming delivery days](docs/screenshots/kitchen-upcoming.webp) | ![Rating recent meals](docs/screenshots/kitchen-rate.webp) | ![Meal details](docs/screenshots/kitchen-details.webp) |

## API for assistants

A JSON API with no auth, for a personal assistant agent or for scripts. `GET /api` returns its
OpenAPI 3.1 spec, with descriptions written for an LLM to read. All data comes from the local
archive, so past days that NTFY no longer returns are included. Every dish carries your history with
it (`times_eaten`, `last_eaten`, `your_avg_rating`) and whether you marked it `not_interested`.

| Endpoint | What |
|---|---|
| `GET /api/v1/status` | today's date, the NTFY connection, the archive's date range and last sync |
| `GET /api/v1/days?from=&to=&alternatives=` | delivery days with meals, dishes, daily totals and the change deadline (default: 7 days back to 14 ahead) |
| `GET /api/v1/days/{date}` | one day, including the selectable alternatives for each meal |
| `GET /api/v1/choices` | every upcoming meal that can still be changed: current dish, default or chosen, number of options |
| `POST /api/v1/meals/{id}/dish` | **choose** a dish (`{"dish_id": …}`) for a meal that can still be changed; changes the real NTFY order |
| `GET /api/v1/dishes/{id}` | ingredients, allergens, all nutrients, tags, and how often you had it |
| `GET /api/v1/stats?from=&to=` | daily averages, totals, most-eaten dishes, your ratings |
| `GET /api/v1/orders` | diet subscriptions and orders with prices |
| `POST /api/sync` | sync with NTFY now instead of waiting for the hourly sync |

```sh
curl -s http://ntfy.yauhen.io/api/v1/days/2026-11-12 | jq '.meals[] | {meal, dish: .dish.name, kcal: .dish.kcal}'
```

Choosing is checked before anything is sent: the meal must exist, its day must still be open
(`can_change`), and the dish must be one of the meal's options. The change is then checked against
NTFY's reply and logged like a choice made in the planner. Rating meals goes through
`POST /api/rate` (`{"item_id", "rating": 1-5, "comment"}`), which is used by the kitchen screen and
is not part of `/api/v1`. The planner's "not interested" marks are set with `POST /api/not-interested`
(`{"configurable_id", "value": true|false}`); `/api/v1` only reports them, as `not_interested` on each dish.

### MCP

The same operations are available to MCP clients (Claude Code, Claude Desktop, OpenClaw, …) at
`/mcp`, over the Streamable HTTP transport (stateless; JSON responses, no SSE):

| Tool | What |
|---|---|
| `get_status` | today, connection, archive range, last sync |
| `get_open_choices` | meals that can still be changed, with deadlines and how many options each has |
| `get_day` | one day with every option for each meal: nutrition, allergens, ratings, your history; optionally one meal (`meal`) and options sorted by a nutrient or rating (`sort_by`, `ascending`) |
| `get_meals` | past and upcoming days in a range |
| `get_dish` | full details of one dish |
| `get_stats` | averages, totals, favourites |
| `get_orders` | diets and orders |
| `choose_dish` | choose a dish for an upcoming meal (writes; the only non-read-only tool) |

The server's instructions tell the agent to propose choices and ask before calling `choose_dish`,
unless you asked for that exact change. Tool results leave out image URLs to save the model's
context. Requests carrying a browser `Origin` from another site (anything but the request's own host or
`NTFY_HOSTNAME`) are rejected, so a web page can't drive the endpoint through your browser; agents
send no `Origin`.

```sh
claude mcp add --transport http ntfy http://ntfy.yauhen.io/mcp     # Claude Code
```

Small local models (say Qwen3-0.6B) get lost in a day's JSON, which is about 20 KB with every
option. `/mcp?detail=brief` serves the same tools but answers in short text: one line per dish
with its ids, main nutrients, NTFY rating and your history, and only the options of meals that can
still be changed. Asked for "the lunch with the most protein", such a model calls
`get_day {"date": …, "meal": "lunch", "sort_by": "protein"}` and only has to read the first line.
Other tools answer with compact JSON, and a refused `choose_dish` starts with "Error, nothing was
changed". Smarter models are better off with the full JSON at `/mcp`.

## Layout

- `src/orion.rs`: API client (login and refresh, deliveries, menu, item change, image proxy).
- `src/model.rs`: turns API responses into days → meals → dishes.
- `src/db.rs`: SQLite archive (history, dish stats, exports).
- `src/images.rs`: photo disk cache and prefetching.
- `src/agent_api.rs`, `src/openapi.json`: the API for assistants and its spec.
- `src/mcp.rs`: the MCP server over the same operations.
- `web/kiosk.*`: the kitchen screen at `/dashboard`.
- `src/main.rs`: HTTP server, startup login, sync loop, exports.
- `web/`: frontend.
- `nix/package.nix`, `nix/module.nix`, `flake.nix`: package, NixOS module, dev shell.
- `API.md`: reverse-engineered API notes.

## License

MIT, see [LICENSE](LICENSE).
