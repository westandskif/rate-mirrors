# Rate Mirrors

![Tag Badge](https://img.shields.io/github/tag/westandskif/rate-mirrors.svg)
[![License: CC BY-NC-SA 3.0](https://img.shields.io/badge/License-CC%20BY--NC--SA%203.0-lightgrey.svg)](https://creativecommons.org/licenses/by-nc-sa/3.0/)

Tests and ranks package mirrors for Arch-based Linux distributions, OpenBSD, or custom mirror lists in ~10–20 seconds from the command line, without root permissions. Filters out outdated mirrors when upstream sync data is available and prints a ready-to-use mirrorlist.

## Quick Start

On Arch Linux, rank mirrors and save the results in one run. The command also prints the list so you can review it.

```bash
rate-mirrors --save=mirrorlist arch
```

On Manjaro, use `rate-mirrors --save=mirrorlist manjaro` instead. To preview without saving, omit `--save=mirrorlist`.

Once you've reviewed the saved list, you can install it and back up the previous one with a single command.

```bash
sudo install -m 644 --backup=simple --suffix=-backup mirrorlist /etc/pacman.d/mirrorlist
```

For a reusable shell function, see [Updating your mirrorlist on Arch Linux](#updating-your-mirrorlist-on-arch-linux).

## When to run rate-mirrors

Run `rate-mirrors` when you set up your system, change networks or locations, or notice slower downloads. If your mirrors work well, **keep your existing mirrorlist**. Skipping the speed tests before routine upgrades saves time and reduces mirror traffic.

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

- Put general options **before** the subcommand (`rate-mirrors --help`) and target-specific options **after** it (`rate-mirrors arch --help`).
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
| `--disable-comments` | Omit `#` progress and summary comments from all output | `false` |
| `--disable-comments-in-file` | Omit `#` comments only from the `--save` file | `false` |
| `--disable-untested-fallback` | Exit with an error if every speed test fails instead of outputting untested filtered mirrors | `false` |

## How It Works

Instead of testing hundreds of mirrors blindly, `rate-mirrors` narrows down candidates in three HTTP stages:

1. **Fetch & filter:** Downloads the target's mirror list, drops syncing or outdated mirrors when upstream status data is available, applies country and protocol filters, and deduplicates identical HTTP/HTTPS mirrors (preferring `https`).
2. **Stage 1 — Global country sweep:** Probes countries in parallel (starting with one mirror per country) to find where your connection gets the best download speed and lowest latency.
3. **Stage 2 — Deepen top regions & neighbors:** Tests more mirrors in the fastest and lowest-latency countries, plus neighboring countries connected by submarine cables or terrestrial links (along with any mirrors that have no country label).
4. **Stage 3 — Sequential re-test:** Re-tests the top mirrors one at a time so parallel downloads don't skew the final measurements, then prints the mirrorlist sorted fastest-first.

**Data attribution:** Submarine cable and IX data from [TeleGeography](https://www2.telegeography.com).

## Examples

### Updating your mirrorlist on Arch Linux

Add this function to `~/.bashrc` or `~/.zshrc`, then run `update-mirrors` whenever you want to refresh your list. Run system upgrades separately as usual.

```bash
update-mirrors() (
    tmpfile=$(mktemp) || exit 1
    trap 'rm -f "$tmpfile"' EXIT

    rate-mirrors --save="$tmpfile" --disable-untested-fallback arch --max-delay=21600 &&
        [ -s "$tmpfile" ] &&
        sudo install -m 644 --backup=simple --suffix=-backup "$tmpfile" /etc/pacman.d/mirrorlist
)
```

The function considers mirrors synced within the last six hours and keeps your current list if all speed tests fail. Only the installation step needs `sudo`. It backs up the previous list to `/etc/pacman.d/mirrorlist-backup`.

### Sample output

`rate-mirrors arch` prefixes progress and rankings with `#` so pacman can use the output directly.

```text
# ==== RESULTS ====
#   1. [SE] SpeedTestResult { speed: 64.6 MB/s; elapsed: 154ms; connection_time: 30ms } -> https://mirror.osbeck.com/archlinux/
#   2. [BY] SpeedTestResult { speed: 61.2 MB/s; elapsed: 163ms; connection_time: 16ms } -> http://mirror.datacenter.by/pub/archlinux/
Server = https://mirror.osbeck.com/archlinux/$repo/os/$arch
Server = http://mirror.datacenter.by/pub/archlinux/$repo/os/$arch
```

### Custom mirrors via stdin

Pipe one URL per line to `rate-mirrors stdin`. You can put a country code before or after the URL, separated by a tab. Use `--separator` to change the delimiter.

```bash
cat mirrors.txt | rate-mirrors stdin \
    --path-to-test="extra/os/x86_64/extra.files" \
    --path-to-return='$repo/os/$arch' \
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
