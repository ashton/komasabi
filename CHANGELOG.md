# Changelog

All notable changes to Komasabi are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.3.0] - 2026-12-18

### Added

- The reader's top bar picks how a page fits the window: "Fit" (the whole page), "Fill" (covering
  the window, panned to see the rest) or "Panels", which shows one panel at a time and steps
  through them before turning the page. The `F` key cycles through those and the page's original
  size.
- `komasabi_reader::panels::detect_panels` finds a page's panels in reading order (left to right,
  or right to left for manga), and the reader's `panels` example outlines them on real pages.

### Fixed

- The macOS `.app` is ad-hoc signed, and the `.dmg` is left unsigned so Gatekeeper opens it once
  downloaded. macOS now explains why Komasabi asks for local network access.

## [0.2.1] - 2026-12-18

### Fixed

- The Linux release build failed to package the AppImage, as current appimagetool refuses an
  `AppRun` that other users can't execute.

## [0.2.0] - 2026-12-18

### Added

- A Library of the volumes and chapters you add from your sources. Home lists its series; reading
  an item opens it on the last page read and moves its progress on, and items from Kavita, Komga
  and Suwayomi sync their read state from the source whenever the Library loads.
- Downloads for reading offline: a series' or an entry's "⋮" menu downloads it, and a new
  Downloads screen lists what's downloaded, to read or remove. A downloaded entry opens from its
  folder, even when its source can't be reached.
- Sources can be removed, after an inline confirmation, along with the items added from them.
- Entry cards show their read state: read covers are dimmed and in-progress ones get a progress
  bar.
- The reader offers the next entry at the end of one, and the previous at its start, and moves on
  to it in the same window.
- The reader's panel (tap the middle of the page) has a strip of page thumbnails to jump through,
  scrolled with its arrows or by swiping, a progress bar, the time spent reading, the page number
  and a fullscreen toggle.
- `kavita-client` and `komga-client` list collections and reading lists.

### Changed

- Sources are browsed live instead of synced: opening one lists its collections (Kavita and Komga
  libraries, collections and reading lists, Suwayomi categories, OPDS feeds, a local folder) and
  opening a collection lists its series. Local folders are now a source type of their own; a
  migration turns existing local libraries into local-folder sources and drops the sync jobs.
- Top-bar Back buttons are a chevron.

### Fixed

- Cached covers of the next entry failed to load in the reader.
- Migrations that rebuild tables no longer trip over foreign-key constraints.

## [0.1.3] - 2026-11-02

### Added

- Reading progress syncs to Kavita. Each page the reader shows is reported to the provider, and the
  last page of a chapter marks it read. Other backends keep ignoring progress for now.
- Touch and click zones in the reader: tap the left third of the page to go back, the right third
  to go forward.

### Fixed

- Touch-drag scrolling now works when the drag starts on a series/chapter card or a list row, with
  flick momentum.
- Opening a volume or chapter on Windows failed because cache file names contained `:`. Cache names
  are now escaped so every platform accepts them.

## [0.1.2] - 2026-10-21

### Added

- `.rpm` and Arch (pacman) packages for Linux releases. Every Linux package installs a `.desktop`
  entry.

### Changed

- Linux release binaries are built on Ubuntu 22.04, so they only need glibc 2.35.

### Fixed

- The release build cache is keyed by runner image.

## [0.1.1] - 2026-10-21

### Added

- Installers for every platform: `.deb` and `.AppImage` on Linux, an NSIS setup `.exe` on Windows,
  and a `.dmg` (plus a zipped `.app`) on macOS.
- The Windows executable carries the Komasabi icon.

## [0.1.0] - 2026-10-21

First release.

### Added

- Aggregate comic/manga libraries from Kavita, Komga, Suwayomi, OPDS catalogs (OPDS 2 and 1.2) and
  local folders into one place.
- Browse libraries and series with cover thumbnails and infinite scrolling, and open a series to
  see its volumes and chapters.
- A streaming page reader, shipped inside the `komasabi` binary.
- Each remote provider is a cargo feature (`kavita`, `komga`, `opds`, `suwayomi`), all on by
  default.
- A self-contained SQLite database in the platform data directory, with migrations embedded in the
  binary.
- Release binaries for Linux, Windows and a universal macOS build.
- Standalone client crates: `kavita-client`, `komga-client`, `opds-client`, `suwayomi-client`.

[0.3.0]: https://github.com/ashton/komasabi/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/ashton/komasabi/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/ashton/komasabi/compare/v0.1.3...v0.2.0
[0.1.3]: https://github.com/ashton/komasabi/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/ashton/komasabi/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/ashton/komasabi/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/ashton/komasabi/releases/tag/v0.1.0
