# Rate Mirrors

![Tag Badge](https://img.shields.io/github/tag/westandskif/rate-mirrors.svg)
[![License: CC BY-NC-SA 3.0](https://img.shields.io/badge/License-CC%20BY--NC--SA%203.0-lightgrey.svg)](https://creativecommons.org/licenses/by-nc-sa/3.0/)

A fast mirror ranking tool that finds the best mirrors for your Linux distribution. It runs a 3-stage HTTP rating pipeline with submarine cable and terrestrial topology data to discover fast mirrors in ~30 seconds.

## Table of Contents

- [Quick Start](#quick-start)
- [Installation](#installation)
- [Supported Distributions](#supported-distributions)
- [Usage](#usage)
- [Common Options](#common-options)
- [Algorithm](#algorithm)
- [Examples](#examples)
- [Exit Codes](#exit-codes)
- [License](#license)

## Quick Start

```bash
# Arch Linux
rate-mirrors arch | sudo tee /etc/pacman.d/mirrorlist

# Manjaro
rate-mirrors manjaro | sudo tee /etc/pacman.d/mirrorlist

# With backup
export TMPFILE="$(mktemp)"; \
    rate-mirrors --save=$TMPFILE arch --max-delay=21600 \
    && sudo mv /etc/pacman.d/mirrorlist /etc/pacman.d/mirrorlist-backup \
    && sudo mv $TMPFILE /etc/pacman.d/mirrorlist

# See all options
rate-mirrors --help
```

## Installation

| Platform | Command | Notes |
|----------|---------|-------|
| Arch Linux (default) | `sudo pacman -S rate-mirrors` | Pre-built, dynamically linked glibc |
| Arch Linux (AUR, binary) | `yay -S rate-mirrors-bin` | Pre-built, statically linked musl |
| Arch Linux (AUR, source) | `yay -S rate-mirrors-git` | Build from source, dynamically linked glibc |
| OpenBSD | `pkg_add rate-mirrors` | From ports |
| GitHub Releases | [Download](https://github.com/westandskif/rate-mirrors/releases) | Pre-built binaries |
| From source | `cargo build --release --locked` | Requires Rust toolchain |

## Supported Distributions

### Arch-based

| Command | Distribution | Notes |
|---------|-------------|-------|
| `rate-mirrors arch` | Arch Linux | Skips outdated/syncing mirrors |
| `rate-mirrors arch4edu` | Arch4edu | |
| `rate-mirrors archarm` | Arch Linux ARM | |
| `rate-mirrors arcolinux` | ArcoLinux | |
| `rate-mirrors artix` | Artix Linux | Skips outdated/syncing mirrors |
| `rate-mirrors blackarch` | BlackArch Linux | |
| `rate-mirrors cachyos` | CachyOS | |
| `rate-mirrors chaotic-aur` | Chaotic-AUR | Arch Linux repository |
| `rate-mirrors archlinuxcn` | Arch Linux CN | Chinese community repo |
| `rate-mirrors endeavouros` | EndeavourOS | Skips outdated mirrors |
| `rate-mirrors manjaro` | Manjaro | Skips outdated mirrors |
| `rate-mirrors rebornos` | RebornOS | |

### Other

| Command | Distribution |
|---------|-------------|
| `rate-mirrors openbsd` | OpenBSD |
| `rate-mirrors stdin` | Custom mirrors (see [Advanced Usage](#advanced-usage-stdin)) |

## Usage

```
rate-mirrors [OPTIONS] <SUBCOMMAND> [SUBCOMMAND-OPTIONS]
```

- Run `rate-mirrors --help` to see base options
- Run `rate-mirrors <subcommand> --help` to see subcommand-specific options
- The tool doesn't need root; use `--allow-root` if you must run as root

## Common Options

| Option | Description | Default |
|--------|-------------|---------|
| `--save=FILE` | Save output to file instead of stdout | - |
| `--concurrency=N` | Number of simultaneous speed tests for country-labeled mirrors (unlabeled mirrors use `--concurrency-for-unlabeled`) | 16 |
| `--exclude-countries=CC,CC` | Exclude countries (comma-separated codes) | - |
| `--include-countries=CC,CC` | Include only listed countries (comma-separated codes; ZZ = unknown). Mutually exclusive with `--exclude-countries` | - |
| `--protocol=PROTO` | Test only specified protocol (http/https) | - |
| `--max-mirrors-to-output=N` | Maximum mirrors to output | - |
| `--disable-comments` | Disable printing comments | false |
| `--disable-untested-fallback` | Exit with error when all speed tests fail instead of outputting untested mirrors | false |
| `--allow-root` | Allow running as root | false |

### Subcommand Options (arch example)

| Option | Description | Default |
|--------|-------------|---------|
| `--completion=N` | Minimum sync completion (0.0-1.0) | 1.0 |
| `--sort-mirrors-by=MODE` | Sort by: score_asc, score_desc, delay_asc, delay_desc | score_asc |

## Algorithm

The tool uses a 3-stage HTTP mirror rating pipeline backed by submarine cable and terrestrial topology data:

### How it works (arch example):

1. Fetch mirrors from [Arch Linux Mirror Status](https://archlinux.org/mirrors/status/json/)
2. Filter out incomplete, outdated, excluded, or duplicate mirrors
3. Sort by mirror score
4. **Stage 1 (Global HTTP sweep):** Probe 1 mirror per active country concurrently (sorting each country's queue so single-country parent domains precede multi-country operators; falling back to a 2nd mirror on failure—preferring a distinct `host:port`—or to a distinct-host 2nd mirror if the 1st responds via an anycast CDN edge) using the configured speed-test timeouts and byte floor
5. **Stage 2 (Deepening & topology neighbors):** Select the deduplicated union of the top 4 countries by Stage 1 download speed and top 4 by lowest connection time (excluding anycast CDN-edge responses unless all Stage 1 results are CDN-edged, while keeping CDN mirrors in the overall ranking pool), and test additional untested mirrors in those countries plus the closest submarine/terrestrial topology-linked neighbors of the top winners — preferring single-country domains and skipping multi-country operators that returned `HTTP 403`/`429` in Stage 1 or were already queued in Stage 2 (then test any unlabeled mirrors with `--concurrency-for-unlabeled`)
6. **Stage 3 (Sequential re-test):** Re-test the top mirrors one at a time (`concurrency = 1`) for an uncontended measurement and output the final ranking sorted by speed

**Data attribution:** Submarine cable and IX data from [TeleGeography](https://www2.telegeography.com).

## Examples

### Everyday use on Arch Linux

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

Notes:
- `sudo true` prompts for password at the start
- `paccache` is from `pacman-contrib`
- `yay` is an AUR helper

Add to `~/.bashrc` or `~/.zshrc`, then run `ua-update-all`.

### Output example

```
# STARTED AT: 2025-08-31 14:04:21.217766 +03:00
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
#   1. [SE] 64.6 MB/s -> https://mirror.osbeck.com/archlinux/
#   2. [BY] 61.2 MB/s -> http://mirror.datacenter.by/pub/archlinux/
#   3. [LT] 54.1 MB/s -> http://mirrors.atviras.lt/archlinux/
# FINISHED AT: 2025-08-31 14:04:34.296066 +03:00 (13.08s)
Server = https://mirror.osbeck.com/archlinux/$repo/os/$arch
Server = http://mirror.datacenter.by/pub/archlinux/$repo/os/$arch
Server = http://mirrors.atviras.lt/archlinux/$repo/os/$arch
```

### Advanced Usage: stdin

For custom mirror lists or unsupported distributions:

```bash
# Input format (tab-separated):
# URL
# COUNTRY<tab>URL
# URL<tab>COUNTRY

cat mirrors.txt | rate-mirrors --concurrency=40 stdin \
    --path-to-test="extra/os/x86_64/extra.files" \
    --path-to-return='$repo/os/$arch' \
    --comment-prefix="# " \
    --output-prefix="Server = "
```

Example `mirrors.txt`:
```
https://mirror-a.example.org/repo/
US	https://mirror-b.example.org/repo/
https://mirror-c.example.org/repo/	DE
```

## Exit Codes

| Code | Meaning |
|------|---------|
| 0 | Success |
| 1 | Error (network failure, invalid arguments, etc.) |

## License

[Creative Commons Attribution-NonCommercial-ShareAlike 3.0 Unported (CC BY-NC-SA 3.0)](https://creativecommons.org/licenses/by-nc-sa/3.0/)

---

<sub>Previously known as "Rate Arch Mirrors" (changed in v0.4.0). [View old README](https://github.com/westandskif/rate-mirrors/blob/98f6417ff30b5148ab80f742c8eb729b78ca20c1/README.md)</sub>
