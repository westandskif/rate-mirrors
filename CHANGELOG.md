# 0.36.0 (2026-12-11)

- added `--max-bytes-per-mirror` / `RATE_MIRRORS_MAX_BYTES_PER_MIRROR` to
  limit each probe, including re-tests, to 10,000,000 bytes by default.
  Each probe requests an HTTP `Range` and stops reading after the chunk that
  reaches or exceeds the limit, even if the mirror ignores the header.
  Set the limit to `0` to disable both the byte limit and the `Range` header.
- if you set `--min-bytes-per-mirror` above 10,000,000, you now need to
  raise `--max-bytes-per-mirror` to at least that value or set it to `0`

# 0.35.1 (2026-12-08)

- pinned the `x86_64-unknown-linux-musl` release build runner to `ubuntu-24.04`
  to avoid `SIGILL` on non-AVX x86-64 CPUs caused by `ubuntu-26.04` runners
  defaulting to `amd64v3` (`x86-64-v3`) toolchain packages

# 0.35.0 (2026-11-29)

- replaced jump-based country exploration with a 3-stage HTTP rating pipeline:
  - Stage 1 (global sweep): probes 1 mirror per active country concurrently
    (pre-sorting each country queue by parent-domain country count; runs a 2nd
    fallback probe preferring a distinct `host:port` on failure, or a distinct
    `host:port` fallback only when the 1st responds via an anycast CDN edge
    header `cf-ray` / `x-amz-cf-id` / `x-fastly-request-id`) using the
    configured test budget
  - Stage 2 (deepening & neighbors): tests additional mirrors in up to 8 seed
    countries (top 4 speed ∪ top 4 lowest connection time, ignoring anycast
    CDN-edge Stage 1 responses when non-CDN results exist while keeping CDN
    mirrors eligible for final ranking; sizing per-seed deepening from
    `--country-test-mirrors-per-country`, `--top-mirrors-number-to-retest`, and
    `--max-mirrors-to-output`, and skipping multi-country parent domains that
    returned `HTTP 403`/`429` in Stage 1 or were already queued in Stage 2) plus
    the closest submarine/terrestrial neighbors of the top 2 speed/latency
    winners, with a labeled low-yield fallback when fewer than
    `max(--top-mirrors-number-to-retest, --max-mirrors-to-output)` mirrors
    succeed (skipped when >8 countries are probed in Stage 1 and every probe
    fails before receiving an HTTP response)
  - Stage 3 (sequential re-test): re-tests top mirrors at concurrency 1 and
    re-sorts re-tested and remaining results together by speed (shortened
    results heading to `==== RESULTS ====`)
- lowered `--per-mirror-timeout` default from `8000` to `3000` ms (now that it
  bounds connect/header setup separately from `--max-per-mirror`) and bumped
  `--country-test-mirrors-per-country` default from `2` to `3`
- deprecated and hid `--max-jumps` / `RATE_MIRRORS_MAX_JUMPS` and
  `--entry-country` / `RATE_MIRRORS_ENTRY_COUNTRY` (accepted and ignored)
- fixed speed-test accuracy and edge cases: share one `reqwest::Client` with
  idle pooling disabled (`pool_max_idle_per_host(0)`), bound
  `--per-mirror-timeout` to connect/header setup separately from the
  `--max-per-mirror` download window, reject non-2xx statuses and mid-stream
  download errors, count mid-stream stalls consistently across clean EOF and
  timeout up to `--max-per-mirror`, and guard against zero-byte / `NaN` speeds
  and `--eps-checks=0`
- removed spurious submarine links on landlocked `VA` and the misattributed
  `US`–`SC` link in `src/countries.json`, and dropped unused runtime
  `cable_connections_number`, `internet_exchanges_number`, and `LinkType`
  fields from compiled `Country`/`LinkTo` structs
- added total elapsed time to the `FINISHED AT` comment
- enforced `--max-mirrors-to-output` when falling back to untested mirrors on
  total speed-test failure
- removed `panic = "abort"` from `[profile.release]` to preserve Tokio per-task
  panic isolation

# 0.34.4 (2026-11-27)

- compacted static country/link data: replaced `&'static str` country codes
  with a 2-byte `CountryCode([u8; 2])` newtype (switching visited/explored sets
  to `HashSet<CountryCode>`), narrowed `LinkTo.distance` (`f64` -> `f32`) and
  `Country` cable/IX counts (`usize` -> `u16`), and removed unused `continent`
  and `other_names` fields from `Country` while keeping all aliases indexed in
  `COUNTRY_LOOKUP` (`LinkTo`: 32 B -> 8 B, `Country`: 40 B on 64-bit)
- added `[profile.release]` (`opt-level = "s"`, `lto = true`,
  `codegen-units = 1`, `panic = "abort"`, `strip = true`) and preserved clean
  exit on stdout broken pipe / write errors while worker threads are active
- dropped `reqwest`'s `charset` feature (preserving leading UTF-8 BOM stripping
  without `encoding_rs`) and trimmed unused features on `tokio`, `futures`,
  `chrono`, and `nix`, cutting the stripped release binary by >50% vs 0.34.3
  (5.46 MiB -> 2.51 MiB; release archive 2.40 MiB -> 1.33 MiB)

# 0.34.3 (2026-11-27)

- generated static country/link slices and a pre-sorted lookup table from
  `src/countries.json` at build time in `build.rs`, removing runtime JSON
  deserialization, `HashMap` initialization, and `unsafe` indexing in
  `src/countries.rs` (smaller release binary, no behaviour change)
- removed now-unused `lazy_static` dependency

# 0.34.2 (2026-11-23)

- `--save` now writes atomically via a temporary file in the destination
  directory (which must be writable), refuses symlinks and non-regular files,
  checks write access on existing files before replacing them, and preserves
  existing file permissions and ownership (`uid`/`gid`, falling back to `gid`
  when unprivileged)
- fixed panics on non-base or unjoinable mirror URLs (such as `data:` or
  `mailto:`) in `archarm`, `arch4edu`, `archlinuxcn`, `blackarch`, `chaotic`,
  `endeavouros`, `rebornos`, and `stdin` targets; malformed entries are now
  skipped instead of aborting

Thanks to Noah Weinberger for responsibly reporting both issues.

# 0.34.1 (2026-10-26)

- moved the country routing dataset out of a ~70k-line Rust literal into
  `src/countries.json`, embedded and deserialized at startup; no behaviour
  change, the crate builds ~5x faster
  [#119 by dest4590](https://github.com/westandskif/rate-mirrors/pull/119)
- `src/countries.json` is kept pretty-printed; `build.rs` strips its line
  breaks and indentation before embedding
- removed unused dependencies `regex` and `select`
  [#118 by dest4590](https://github.com/westandskif/rate-mirrors/pull/118)

# 0.34.0 (2026-10-18)

- added retries for mirror-list fetching: transient failures (timeouts,
  connection errors, 408/429/500/502/503/504) are retried, honouring
  `Retry-After` up to 5s; each retry is reported as a `RETRY` comment line
  [#114 by Dogo009](https://github.com/westandskif/rate-mirrors/pull/114)
- added option `--fetch-mirrors-attempts` / `RATE_MIRRORS_FETCH_MIRRORS_ATTEMPTS`
  (default 3) to all targets that fetch a mirror list
- `--fetch-mirrors-timeout` is now the total budget across all attempts, and
  its default is 30000 ms for every target (was 15000 for all but arch)
- CachyOS: skip mirrors the dashboard API reports with `overall_status: error`;
  previously they passed the `--max-delay` filter because their delay is `null`
- CachyOS: lowered the default `--max-delay` from 86400 to 10000 seconds,
  matching the official `cachyos-rate-mirrors` wrapper

# 0.33.0 (2026-09-19)

- added `--include-countries` / `RATE_MIRRORS_INCLUDE_COUNTRIES` to select only
  mirrors from listed countries (comma-separated 2-letter ISO codes,
  case-insensitive); use `ZZ` to include mirrors with undefined country;
  mutually exclusive with `--exclude-countries`
  [#112 by stepnem](https://github.com/westandskif/rate-mirrors/pull/112)

# 0.32.0 (2026-09-13)

- **! BREAKING CHANGE !** switched Artix mirror source to the archweb status JSON
  (`https://status.artixlinux.org/mirrors/status/json/`), which reports per-mirror
  sync completion, delay and score; the artix option `--mirror-list-file` /
  `RATE_MIRRORS_MIRROR_LIST_FILE` is replaced by `--mirror-source` /
  `RATE_MIRRORS_MIRROR_SOURCE` and expects that JSON (url or file), not a pacman
  mirrorlist; to rank a mirrorlist of your own, feed its mirror base urls (one per
  line, no `$repo/os/$arch`) to `rate-mirrors stdin` instead
  [#110 by CorySanin](https://github.com/westandskif/rate-mirrors/pull/110)
- added Artix options `--completion`, `--max-delay`, `--sort-mirrors-by`,
  `--fetch-first-tier-only` with the same semantics, defaults and env names as for
  arch; by default artix now skips mirrors that are not fully synced or older than
  a day, so fewer mirrors are tested than from the old mirrorlist (37 of the
  previous 53 at review time); pass `--completion 0.95` to relax
- the shared env vars `RATE_MIRRORS_COMPLETION`, `RATE_MIRRORS_MAX_DELAY`,
  `RATE_MIRRORS_SORT_MIRRORS_BY`, `RATE_MIRRORS_MIRROR_SOURCE` and
  `RATE_MIRRORS_FETCH_FIRST_TIER_ONLY` now apply to artix as well

# 0.31.0 (2026-07-29)

- switched CachyOS default mirror source to the dashboard JSON API (country
  codes and sync-delay metadata), with plain pacman mirrorlist fallback
  [#108 by vnepogodin](https://github.com/westandskif/rate-mirrors/pull/108)
- added CachyOS option `--max-delay` / `RATE_MIRRORS_MAX_DELAY` to skip stale
  mirrors (JSON API only)

# 0.30.0 (2026-07-26)

- switched TLS backend from vendored OpenSSL to rustls (ring crypto provider):
  no OpenSSL/LibreSSL is needed at build or run time anymore, which fixes
  building against newer LibreSSL (>= 4.1) and speeds up builds; verified
  against all 486 active Arch https mirrors with zero TLS regressions
- note for packagers: the `openssl` dependency can be dropped
- fixed CachyOS country parsing: read `code=XX` from upstream mirrorlist
  comments so country hopping and `--exclude-countries` work again

# 0.29.0 (2026-05-17)

- added URL-or-file mirror source options for mirror list fetching
- added option `--mirror-source` / `RATE_MIRRORS_MIRROR_SOURCE` for URL-or-file custom mirror source
- added option `--mirror-list-file` / `RATE_MIRRORS_MIRROR_LIST_FILE` for URL-or-file Server-line mirror file
- fixed panic when stdout is closed, for example when piping output to `head` (kudos to `Anexen`)

# 0.28.3 (2026-04-16)

- fixed chaotic-aur mirrorlist parsing [#101 by binarynoise](https://github.com/westandskif/rate-mirrors/pull/101)
- added user agent [#102](https://github.com/westandskif/rate-mirrors/issues/102)

# 0.28.2 (2026-03-14)

- fixed hang after re-testing top mirrors caused by tokio Runtime drop [#99 by ptr1337](https://github.com/westandskif/rate-mirrors/pull/99)

# 0.28.1 (2026-02-25)

- updated Chaotic-AUR mirrorlist URL to use the main GitLab repo [#97 by viktor4096](https://github.com/westandskif/rate-mirrors/pull/97)

# 0.28.0 (2026-02-15)

- added `ZZ` pseudo-code to `--exclude-countries` to filter out mirrors with undefined country

# 0.27.0 (2026-02-08)

- added Arch4edu support (`arch4edu`)

# 0.26.0 (2026-02-08)

- added `--disable-untested-fallback` to exit with error when all speed tests fail
- centralized protocol and country filtering before speed tests
- added mirror deduplication by host, port, and path with `https` preference
- added positive-value validation for `--max-mirrors-to-output`
- added startup version comment and explicit blank-output error handling

# 0.25.0 (2026-01-16)

- improved error messages when fetching mirrors fails:
  - HTTP errors (429, 500, etc.) now show status code and URL instead of "error decoding response body"
  - timeout errors now include the URL instead of showing empty string
  - JSON/text decoding errors now include the URL for context

# 0.24.0 (2026-01-16)

- added base option `--exclude-countries` to skip mirrors from certain
  countries (comma separated 2-letter ISO country codes)
- fixed manjaro mirror delay calculation (hours were incorrectly treated as minutes)
- fixed manjaro URL handling in mirror parsing

# 0.23.0 (2025-12-16)

- update artix mirrorlist, handling comments, preserving country labels [#83 by Sachin-Bhat](https://github.com/westandskif/rate-mirrors/pull/83/files)

# 0.22.0 (2025-08-31)

- added option to limit number of mirrors to output [#78 by catap](https://github.com/westandskif/rate-mirrors/pull/78)


# 0.21.0 (2025-08-29)

- changed duration format in debug output [#76 by damentz](https://github.com/westandskif/rate-mirrors/pull/76)

# 0.20.0 (2025-04-28)

- added OpenBSD support [#71 by catap](https://github.com/westandskif/rate-mirrors/pull/71)

# 0.19.2 (2025-04-02)

- fixed `--save` to only write to file on success [#70 by googlebleh](https://github.com/westandskif/rate-mirrors/pull/70)

# 0.19.1 (2025-03-03)

- added ArcoLinux support
- changed edition to 2024, minimum supported rust version to 1.85

# 0.18.0 (2024-06-21)

- archlinux: add flag to rank only tier 1 mirrors [#62 by vnepogodin](https://github.com/westandskif/rate-mirrors/pull/62)

# 0.17.0 (2023-11-09)

- added BlackArch support [#53](https://github.com/westandskif/rate-mirrors/issues/53)
- started to return non-zero code when there are no mirrors left after
  pre-filtering

# 0.16.4 (2023-07-28)

- changed rebornos mirrorlist url[#49 by SoulHarsh007](https://github.com/westandskif/rate-mirrors/pull/49)

# 0.16.3 (2023-07-26)

- changed artix mirrorlist url [#48 by marcuscastelo](https://github.com/westandskif/rate-mirrors/pull/48)

# 0.16.2 (2023-07-17)

- reverted `--save` (base), `--version-mirror-concurrency` (endeavouros),
  `--separator` (stdin) option name

# 0.16.1 (2023-07-17)

- reverted `--eps-checks` default to 40 (back to strict threshold on early
  speed test exit in cases where speed is stable)
- fixed `--version` option

# 0.16.0 (2023-07-16)

- added environment variables support, see e.g. `rate-mirrors --help` and
  `rate-mirrors arch --help` for details
- softened the threshold, when the tool considers that country jumping yielded
  too few results and falls back to testing all the mirrors
- increased `--concurrency` default to 16. Better support for fast connections.
- increased `--per-mirror-timeout` default to 8000ms. Better support for slow
  connections.
- added new option: `--max-per-mirror` - maximum downloading time, required to
  measure mirror speed, in milliseconds, default is 1000ms. This limit speeds
  up tests as there's not much sense in download times more than 1000ms to get
  a sense of a mirror speed.

# 0.15.3 (2023-07-09)

- switched to rust stable
- updated dependencies

# 0.15.2 (2023-06-28)

- changed `max-delay` type to signed int because
  `https://archlinux.org/mirrors/status/json/` replied with `"delay": -7`

# 0.15.1 (2023-05-23)

- fixed mirrors url for artix [#42 by Giga-Bowser](https://github.com/westandskif/rate-mirrors/pull/42)
- changed arch, archarm and manjaro to use "extra.files" instead of
  "community.files" for speed testing by default

# 0.15.0 (2023-02-12)

 - added `--disable-comments-in-file` so when `save` option is used, it no
   longer prints comments to it, e.g.: `rate-mirrors --disable-comments-in-file --save abc.txt artix`
   [#38 by ErenKarakas1](https://github.com/westandskif/rate-mirrors/pull/38)

# 0.14.0 (2023-01-27)

 - added fallback to untested mirrors in case if all tests fail [#36 by vnepogodin](https://github.com/westandskif/rate-mirrors/pull/36)
 - updated dependencies

# 0.13.0 (2023-01-26)

 - added support of Archlinux Chinese community mirrors - `archlinuxcn` [#35 by teppyboy](https://github.com/westandskif/rate-mirrors/pull/35)

# 0.12.0 (2023-01-26)

 - added Archlinux Chaotic-AUR mirrors support - `chaotic-aur` [#34 by teppyboy](https://github.com/westandskif/rate-mirrors/pull/34)

# 0.11.1 (2022-08-30)

 - fixed `archarm` output

# 0.11.0 (2022-08-15)

- added Archlinux ARM support - [#30](https://github.com/westandskif/rate-mirrors/pull/30)
- added `--concurrency-for-unlabeled` option (default: 40) to speed up cases
  when country hopping yields too few results and we have to fall back to
  testing the remainder. The remainder may contain tens or hundreds of mirrors,
  so it makes sense to have separate default concurrency for unlabeled mirrors
  (ones without country). This should not worsen results too much because
  there's still `--top-mirrors-number-to-retest` (default: 5) with `1`
  concurrency.

# 0.10.0 (2022-05-25)

- added `--disable-comments` flag to suppress comment printing

# 0.9.3 (2022-05-17)

- fixed stdin `--path-to-return` bug, submitted by [arthurflor23](https://github.com/westandskif/rate-mirrors/issues/28)

# 0.9.2 (2022-03-20)

- code refactoring by [Anexen](https://github.com/Anexen)
- left aside debian/ubuntu mirrors support for now

# 0.9.1 (2022-03-14)

- fixed formatting of SpeedTestResult Display

# 0.9.0 (2022-01-06)

- added initial EndeavourOS support

# 0.8.0 (2022-01-05)

- added `--output-prefix` option to `rate-mirrors stdin` subcommand, e.g. to
  append `Server = ` to resulting lines

# 0.7.0 (2021-12-31)

- added CachyOS support - [#21](https://github.com/westandskif/rate-mirrors/pull/21)

# 0.6.3 (2021-12-29)

- commented out never read field - [#19](https://github.com/westandskif/rate-mirrors/issues/19)

# 0.6.2 (2021-12-29)

- fixed comments: store_asc -> score_asc - [#18](https://github.com/westandskif/rate-mirrors/issues/18)

# 0.6.1 (2021-12-21)

- fixed `--protocol` option when used in `--protocol http` form - [#17](https://github.com/westandskif/rate-mirrors/pull/17)

# 0.6.0 (2021-11-21)

- added ArtixLinux support
- added clear error messages

# 0.5.1 (2021-09-22)

- fixed dead code warning - [#9](https://github.com/westandskif/rate-mirrors/issues/9)
- brought package version up to date with the tag - [#10](https://github.com/westandskif/rate-mirrors/issues/10)

# 0.5.0 (2021-07-15)

- Added RebornOS support

# 0.4.0 (2021-06-24) -- BREAKING CHANGES

- **! BREAKING CHANGE !** now the tool is named "rate mirrors"
- **! BREAKING CHANGE !** now there are three subcommands for three different modes:

  - arch
  - manjaro
  - stdin

  See the readme for details.

  Configuration options are also split into common ones (which go before
  subcommand) and mode-specific ones (which go after)

- Added `--allow-root` option to run as root

# 0.3.0 (2021-05-20)

- Added `--save` option to write output to file
- Now it fails when run as root

# 0.2.1 (2021-02-22)

- Enabled _vendored_ feature for `openssl-sys` crate to allow for musl builds

# 0.2.0 (2021-02-21)

- Added `--sort-mirrors-by` option to control how mirrors are initially sorted
  within the country, `score_asc` by default. The full list of options is:
  _score_asc, score_desc, delay_asc, delay_desc, random_

- Added `--protocol` option to control acceptable protocols `https`, `http`. Both
  both are enabled by default. Rsync not supported.

# 0.1.0 (2021-01-17)

Initial.
