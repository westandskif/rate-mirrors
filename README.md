# Rate Mirrors

![Tag Badge](https://img.shields.io/github/tag/westandskif/rate-mirrors.svg)
[![License: CC BY-NC-SA 3.0](https://img.shields.io/badge/License-CC%20BY--NC--SA%203.0-lightgrey.svg)](https://creativecommons.org/licenses/by-nc-sa/3.0/)

Tests and ranks package mirrors for Arch-based Linux distributions, OpenBSD, or custom mirror lists in ~10–20 seconds from the command line, without root permissions. Filters out outdated mirrors when upstream sync data is available and prints a ready-to-use mirrorlist.

## Quick Start

```bash
# Preview ranked mirrors on stdout
rate-mirrors arch

# Arch Linux: write to /etc/pacman.d/mirrorlist
rate-mirrors arch | sudo tee /etc/pacman.d/mirrorlist

# Manjaro: write to /etc/pacman.d/mirrorlist
rate-mirrors manjaro | sudo tee /etc/pacman.d/mirrorlist

# See all base and subcommand flags
rate-mirrors --help
rate-mirrors arch --help
```

> **Note:** Piping directly to `sudo tee` overwrites `/etc/pacman.d/mirrorlist` as soon as output starts. To leave your existing mirrorlist untouched if a run fails or is interrupted, save to a temporary file first with `--save` as shown in [Everyday use on Arch Linux](#everyday-use-on-arch-linux).

## Installation

| Platform | Command / Link | Notes |
|----------|----------------|-------|
| Arch Linux (`extra`) | `sudo pacman -S rate-mirrors` | Official package (dynamically linked, glibc) |
| Arch Linux (AUR, binary) | `yay -S rate-mirrors-bin` | Pre-built static binary (musl) |
| Arch Linux (AUR, git) | `yay -S rate-mirrors-git` | Built from latest source (glibc) |
| OpenBSD | `pkg_add rate-mirrors` | From ports |
| GitHub Releases | [Releases](https://github.com/westandskif/rate-mirrors/releases) | Pre-built static Linux binaries (archive binary is `rate_mirrors`; install on `PATH` as `rate-mirrors`) |
| From source | `cargo build --release --locked` | Rust 1.85+; outputs `target/release/rate_mirrors` (install on `PATH` as `rate-mirrors`) |

## Supported Distributions

| Command | Target | Notes |
|---------|--------|-------|
| `rate-mirrors arch` | Arch Linux | Skips syncing and outdated mirrors |
| `rate-mirrors artix` | Artix Linux | Skips syncing and outdated mirrors |
| `rate-mirrors cachyos` | CachyOS | Skips errored and outdated mirrors (with default status API) |
| `rate-mirrors endeavouros` | EndeavourOS | Skips outdated mirrors |
| `rate-mirrors manjaro` | Manjaro | Skips outdated mirrors; filters by `--branch` |
| `rate-mirrors arch4edu` | Arch4edu | Arch Linux community repository |
| `rate-mirrors archarm` | Arch Linux ARM | |
| `rate-mirrors archlinuxcn` | Arch Linux CN | Chinese community repository |
| `rate-mirrors arcolinux` | ArcoLinux | |
| `rate-mirrors blackarch` | BlackArch Linux | |
| `rate-mirrors chaotic-aur` | Chaotic-AUR | Arch Linux third-party repository |
| `rate-mirrors rebornos` | RebornOS | |
| `rate-mirrors openbsd` | OpenBSD | Outputs mirror URLs (use `--max-mirrors-to-output=1` for `/etc/installurl`) |
| `rate-mirrors stdin` | Custom list | Reads URLs from stdin (see [Custom mirrors via stdin](#custom-mirrors-via-stdin)) |

## Usage

```text
rate-mirrors [OPTIONS] <SUBCOMMAND> [SUBCOMMAND-OPTIONS]
```

- Base options go **before** `<SUBCOMMAND>` (`rate-mirrors --help`); target-specific options go **after** it (`rate-mirrors <subcommand> --help`).
- Configuration flags also accept `RATE_MIRRORS_*` environment variables (listed in `--help`, e.g. `RATE_MIRRORS_MAX_DELAY=21600`).
- Running as root is refused unless `--allow-root` (or `RATE_MIRRORS_ALLOW_ROOT=true`) is set.

## Common Options

| Option | Description | Default |
|--------|-------------|---------|
| `--save=FILE` | Atomically write output to `FILE` on success (in addition to stdout) | - |
| `--protocol=PROTO` | Test only `http` or `https` (repeatable; defaults to both, preferring `https` when a mirror offers both) | both |
| `--include-countries=CC,CC` | Test only listed 2-letter ISO country codes (`ZZ` = unknown; mutually exclusive with `--exclude-countries`) | - |
| `--exclude-countries=CC,CC` | Skip listed 2-letter ISO country codes (`ZZ` = unknown; mutually exclusive with `--include-countries`) | - |
| `--max-mirrors-to-output=N` | Output at most `N` mirrors | all |
| `--max-bytes-per-mirror=BYTES` | Maximum bytes to download per mirror probe (`0` = unlimited; sends HTTP `Range` and stops client-side) | `10000000` |
| `--concurrency=N` | Parallel speed tests for country-labeled mirrors (`--concurrency-for-unlabeled`, default `40`, applies when country is unknown) | `16` |
| `--disable-comments` | Omit `#` progress and summary comments from all output | `false` |
| `--disable-comments-in-file` | Omit `#` comments only from the `--save` file | `false` |
| `--disable-untested-fallback` | Exit with an error if every speed test fails instead of outputting untested filtered mirrors | `false` |
| `--allow-root` | Allow running as root | `false` |

### Subcommand Options (`arch` example)

| Option | Description | Default |
|--------|-------------|---------|
| `--max-delay=SECONDS` | Maximum seconds since last mirror sync (e.g. `21600` = 6 hours) | `86400` |
| `--completion=RATIO` | Minimum mirror sync completion (`0.0`–`1.0`) | `1` |
| `--sort-mirrors-by=MODE` | Order before testing: `score_asc`, `score_desc`, `delay_asc`, `delay_desc`, `random` | `score_asc` |
| `--fetch-first-tier-only` | Test only Tier 1 mirrors | `false` |

## How It Works

Instead of testing hundreds of mirrors blindly, `rate-mirrors` narrows down candidates in three HTTP stages:

1. **Fetch & filter:** Downloads the target's mirror list, drops syncing or outdated mirrors when upstream status data is available, applies country and protocol filters, and deduplicates identical HTTP/HTTPS mirrors (preferring `https`).
2. **Stage 1 — Global country sweep:** Probes countries in parallel (starting with one mirror per country) to find where your connection gets the best download speed and lowest latency.
3. **Stage 2 — Deepen top regions & neighbors:** Tests more mirrors in the fastest and lowest-latency countries, plus neighboring countries connected by submarine cables or terrestrial links (along with any mirrors that have no country label).
4. **Stage 3 — Sequential re-test:** Re-tests the top mirrors one at a time so parallel downloads don't skew the final measurements, then prints the mirrorlist sorted fastest-first.

**Data attribution:** Submarine cable and IX data from [TeleGeography](https://www2.telegeography.com).

## Examples

### Everyday use on Arch Linux

Add to `~/.bashrc` or `~/.zshrc`, then run `ua-update-all`:

```bash
alias ua-drop-caches='sudo paccache -rk3; yay -Sc --aur --noconfirm'
alias ua-update-all='export TMPFILE="$(mktemp)"; \
    sudo true; \
    rate-mirrors --save=$TMPFILE arch --max-delay=21600 \
      && sudo mv /etc/pacman.d/mirrorlist /etc/pacman.d/mirrorlist-backup \
      && sudo mv $TMPFILE /etc/pacman.d/mirrorlist \
      && ua-drop-caches \
      && yay -Syyu --noconfirm'
```

- `sudo true` prompts for your `sudo` password upfront.
- `--save=$TMPFILE` writes the file only when `rate-mirrors` succeeds; `--max-delay=21600` restricts candidates to mirrors synced within the last 6 hours.
- `paccache` comes from `pacman-contrib`; `yay` is an AUR helper.

### Sample output

Progress and summary lines use `#` comments, so the full output is already a valid mirrorlist (abbreviated below):

```text
# STARTED AT: 2025-08-31 14:04:21.217766 +03:00
# VERSION: 0.35.0
# ARGS: rate-mirrors arch
# FETCHED MIRRORS: 1147
# MIRRORS LEFT AFTER FILTERING: 730
# STAGE 1: PROBING 58 COUNTRIES...
# [DE] SpeedTestResult { speed: 29.0 MB/s; elapsed: 400ms; connection_time: 21ms }
# [SE] SpeedTestResult { speed: 48.2 MB/s; elapsed: 400ms; connection_time: 34ms }
# ...
# STAGE 1: 54/58 COUNTRIES SUCCEEDED
#
# STAGE 2: DEEPENING SE, DE, NL, PL, BY + NEIGHBORS: LT, CZ, FI
# [SE] SpeedTestResult { speed: 61.4 MB/s; elapsed: 760ms; connection_time: 31ms }
# [LT] SpeedTestResult { speed: 54.1 MB/s; elapsed: 810ms; connection_time: 28ms }
# ...
#
# RE-TESTING TOP MIRRORS
# [SE] SpeedTestResult { speed: 64.6 MB/s; elapsed: 745ms; connection_time: 30ms }
# [BY] SpeedTestResult { speed: 61.2 MB/s; elapsed: 786ms; connection_time: 16ms }
# ==== RESULTS ====
#   1. [SE] SpeedTestResult { speed: 64.6 MB/s; elapsed: 745ms; connection_time: 30ms } -> https://mirror.osbeck.com/archlinux/
#   2. [BY] SpeedTestResult { speed: 61.2 MB/s; elapsed: 786ms; connection_time: 16ms } -> http://mirror.datacenter.by/pub/archlinux/
#   3. [LT] SpeedTestResult { speed: 54.1 MB/s; elapsed: 810ms; connection_time: 28ms } -> http://mirrors.atviras.lt/archlinux/
#   ...
# FINISHED AT: 2025-08-31 14:04:34.296066 +03:00 (13.08s)
Server = https://mirror.osbeck.com/archlinux/$repo/os/$arch
Server = http://mirror.datacenter.by/pub/archlinux/$repo/os/$arch
Server = http://mirrors.atviras.lt/archlinux/$repo/os/$arch
...
```

### Custom mirrors via stdin

For unsupported distributions or custom mirror lists, pipe URLs (with optional tab-separated country codes) to `stdin`:

```bash
# Accepted line formats (tab-separated by default; override with --separator):
#   URL
#   COUNTRY<tab>URL
#   URL<tab>COUNTRY

cat mirrors.txt | rate-mirrors --concurrency=40 stdin \
    --path-to-test="extra/os/x86_64/extra.files" \
    --path-to-return='$repo/os/$arch' \
    --comment-prefix="# " \
    --output-prefix="Server = "
```

Example `mirrors.txt`:

```text
https://mirror-a.example.org/repo/
US	https://mirror-b.example.org/repo/
https://mirror-c.example.org/repo/	DE
```

## License

[Creative Commons Attribution-NonCommercial-ShareAlike 3.0 Unported (CC BY-NC-SA 3.0)](https://creativecommons.org/licenses/by-nc-sa/3.0/)

---

<sub>Previously known as "Rate Arch Mirrors" (changed in v0.4.0). [View old README](https://github.com/westandskif/rate-mirrors/blob/98f6417ff30b5148ab80f742c8eb729b78ca20c1/README.md)</sub>
