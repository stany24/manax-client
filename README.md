# Manax client

Manax is a self-hosted server for your comics and manga collection. This is its desktop client, for Linux, Windows and
macOS: it reads from a [Manax server](https://git.stan-gouvernon.ch/Stany24/manax-server), uploads to it and manages
it.

> [!NOTE]
> Manax is in beta. It is used day to day, but formats and the API may still change between releases.

**New to Manax?** Set up the [server](https://git.stan-gouvernon.ch/Stany24/manax-server) first: its README is the
starting point.

| Repository | What it is |
| --- | --- |
| [manax-server](https://git.stan-gouvernon.ch/Stany24/manax-server) | The server: an HTTP API on SQLite. Start here. |
| [manax-client](https://git.stan-gouvernon.ch/Stany24/manax-client) | The desktop client (this repository). |
| [manax-backup](https://git.stan-gouvernon.ch/Stany24/manax-backup) | An optional backup server the main server copies its data to. |
| [manax-library](https://git.stan-gouvernon.ch/Stany24/manax-library) | The code they share: the API's data types and its client, for developers. |

## What it does

- **Browse** each library as a grid of covers, with filters, sorting and search; the home page shows the series added
  last, the new chapters and what to continue reading.
- **Read** in pages (left to right, right to left, vertical), as a long strip, or let the reader pick from the shape
  of the pages; double pages, fit and zoom. Progress and reading time are saved on the server, and changes made
  elsewhere show up live.
- **Upload**: the server converts nothing, so the client prepares chapters before sending them (see below).
- **Manage**: series (created by hand or from an upload folder), tags, people, volumes, users and their permissions,
  ranks and a tier list, reading stats, issues found in chapters, and the server's settings, features, limits and
  backup.
- **Import** a Komga library, and fill in series details from metadata sources.
- English and French, light and dark themes, an accent colour of your choice.

### Uploading

The upload page works on folders of **your computer**, sent over the network. Set them in Settings › Upload: one or
more **source folders**, where your new chapters arrive, and a **processing folder**, where the client prepares them.

> [!WARNING]
> The upload **moves** your files out of the source folders, converts them in place and, once the server has them,
> deletes them: only the converted chapters on the server remain. Point it at copies, never at your only copy of a
> collection.

Lay out a source folder one folder per series, and in it one chapter per folder of images or per archive:

```
Source folder/
├── One Piece/
│   ├── Chapter 1/          (JPEG, PNG, WebP, HEIF/HEIC, AVIF or JPEG XL images)
│   ├── Chapter 2.cbz
│   └── One Piece - ch. 3 [Group].cbr
└── Berserk/
    └── Vol. 1 Ch. 001.zip
```

A source folder whose name ends in `(EN)` or `(ALL)` is taken as a group of series folders, as some downloaders write
them. PDF and EPUB are not read.

**Chapter numbers** come from the folder or archive names: the number after `chapter`, `chap`, `ch`, `episode` or `ep`,
else the last number outside brackets. They are whole numbers: a chapter 10.5 cannot be told from chapter 10.
Volumes are not read from the names; set them on the series page.

**Special chapters** (the bonus scenes of a volume or a season) have a title and a place instead of a number. Once
their feature is on, mark their folder with "Special chapter…" in the manual cleanup: the auto upload then sends it as
one. They are never guessed from a decimal in the name.

The steps, each on its own tab:

1. **Fetch** moves what is in the source folders to the processing folder.
2. **Auto cleanup** extracts the archives, converts the images (below), splits very tall pages, merges very short
   ones, and deletes the file types you listed.
3. **Manual cleanup** shows each chapter page by page, to delete, merge or crop pages.
4. **Auto upload** packs each chapter as a CBZ and uploads it. The first time, each series folder is linked to a
   series on the server: the client offers those with the same name or whose chapters it follows, or creates a new
   series named after the folder. The link is remembered for the next uploads. Folders of a series with the same chapter
   number, such as 12.1 and 12.2, can be merged into one chapter first. When the server already has a chapter, both are
   shown side by side at the end, and you keep one, add the new pages to the end of the current chapter, or upload the
   new one under another number. A chapter without a number in its name is shown then too, to be given one.

**Image conversion.** The server stores pages in one format, WebP at quality 94 and at most 800 px wide unless the
owner changes it in Server settings › Storage (JPEG, PNG or WebP, quality, widths up to 8000 px). 800 px can look soft
on high-resolution screens: choose before the first upload, as pages already stored are never converted again, short
of replacing each chapter (its menu on the series page, Replace file…). A page already in that format, no
wider and of no higher quality is kept as it is. Any other page is re-encoded, which is lossy except to PNG, at the
server's quality or the page's own if lower, and scaled down to the width if wider. JPEG XL pages are always
re-encoded.

### Importing from Komga

In Server settings › Import, enter the address of your Komga server and a Komga **admin** account. The client copies
the libraries, users (created with generated passwords, shown until you sign out), tags, people, series with their
covers, every chapter and the reads. Turn off "Import chapter names" to leave the chapters without names: names an
earlier import gave are then removed too (the Manax server must be up to date). Each book is downloaded from Komga, converted only if it does not fit the
server's formats, and uploaded: it takes as long as downloading and uploading the whole library, and the Manax
server needs room for all of it.

### Metadata sources

Series details (description, tags, people, related series…) can be filled in from source plugins. Plugins are JSON
files, never code. A server starts with none: those for AniList, MangaDex and MangaUpdates are in
[manax-sources](https://git.stan-gouvernon.ch/Stany24/manax-sources). The owner adds them from a file in Server
settings › Sources, once the source plugins feature is on. The format is defined in
[manax-library's `src/dto/source.rs`](https://git.stan-gouvernon.ch/Stany24/manax-library/src/branch/main/src/dto/source.rs).

## Installing

Download the archive for your system from the [releases](https://git.stan-gouvernon.ch/Stany24/manax-client/releases),
from the same release as your server:

- **Linux** (`linux-x86_64.tar.gz`): the `manax-client` binary, a `.desktop` file and an icon. It needs glibc 2.28
  or newer (Debian 10, Ubuntu 20.04, Fedora 29 or later; not Alpine), and fontconfig and FreeType, which desktop
  systems already have. x86_64 only, and no distribution package yet.
- **Windows** (`windows-x86_64.zip`): `manax-client.exe`, nothing to install. It is not signed: if SmartScreen stops it,
  choose More info › Run anyway.
- **macOS** (`macos-universal.tar.gz`): `Manax.app`, for Intel and Apple silicon. It is not notarized: macOS
  refuses it the first time, then allow it in System Settings › Privacy & Security › Open Anyway.

Start it, enter the address of your server (for example `http://your-server:5246`) and sign in. On a new server, it
asks you to create the owner account.

The client does not update itself: to upgrade, download the new release, the same as your server's.

It keeps its settings, sign-in and logs in `~/.config/manax-client` on Linux (or `$XDG_CONFIG_HOME`),
`%APPDATA%\manax-client` on Windows and `~/Library/Application Support/manax-client` on macOS. Set
`MANAX_CLIENT_DATA_DIR` to use another folder.

## Building from source

You need a recent stable Rust toolchain, with [manax-library](https://git.stan-gouvernon.ch/Stany24/manax-library)
cloned beside this repository at the same release tag. On Linux, install fontconfig's development files too
(`libfontconfig-dev` on Debian and Ubuntu, `fontconfig` on Arch).

```sh
VERSION=v0.5.0
git clone --branch $VERSION https://git.stan-gouvernon.ch/Stany24/manax-library.git
git clone --branch $VERSION https://git.stan-gouvernon.ch/Stany24/manax-client.git
cd manax-client
cargo run --release
```

`cargo test` runs the test suite. `packaging/release.sh` builds the release archives from Linux, cross-compiling
Windows and macOS. It needs `cargo-about` and `jq`, plus Docker for Linux, `cargo-xwin`, `clang`, `lld`, `cmake` and
`7z` for Windows, and a macOS SDK in `SDKROOT` for macOS.

## Contributing

Bug reports, ideas and pull requests are welcome on the GitHub mirror of the repository they concern:
[server](https://github.com/stany24/manax-server/issues), [client](https://github.com/stany24/manax-client/issues),
[backup](https://github.com/stany24/manax-backup/issues) or
[library](https://github.com/stany24/manax-library/issues). Pull requests are merged by hand into the main repository,
which the mirror follows.

When reporting a bug, attach the day's `anonymized-logs` file from the `logs` folder above. It hides titles, paths and
addresses, but error messages are written as they are and may still hold some: read it before posting it.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.

The client is built with [Slint](https://slint.dev), used under its royalty-free license. The licenses of all the
third-party software built into the client are listed on its About page, from
[packaging/third-party-licenses.json](packaging/third-party-licenses.json). The fonts, Inter and Space Grotesk, are
under the SIL Open Font License ([ui/fonts/](ui/fonts/)).

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project by you,
as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
