# Unpack

A small macOS app (Tauri 2) with three modes:

- **Extract archive**: drives 7-Zip (`7zz`) and RARLAB `unrar`: multi-part archives, passwords and a
  free-space check before extracting. Choosing an archive lists its files (filter, sort by path or
  size) before anything is extracted.
- **Make PS5 FPKG**: turns a PS5 game folder, an `.exfat` image, or a `.zip` / `.7z` / `.rar` holding one, into a debug
  FPKG `.pkg` (Kraken-compressed), using the
  [`ps5-dump-forge`](https://github.com/quer3q/ps5-dump-forge) CLI. An archive is read in place:
  nothing is extracted to disk first. **Make exFAT** writes the same game as an uncompressed `.exfat`
  image instead. Dropping a folder on the window switches to this mode.
- **View PKG**: opens a PS5 debug FPKG: cover, title, title/content ID, version, firmware, package vs
  content size, package internals, a filterable file list, **Extract all** (pkg → game folder),
  **Make exFAT** (pkg → `.exfat` image) and **Copy content ID**. Retail PS5 packages and PS4 packages are recognised and refused, because they
  are encrypted. Dropping a `.pkg` on the window opens it here.

## Requirements

- macOS 12 or later
- For extracting: `brew install sevenzip` (provides `7zz`). For `.rar` files that 7-Zip can't decode,
  RARLAB's [`unrar`](https://www.rarlab.com/download.htm) in `/opt/homebrew/bin` or `/usr/local/bin`
- For PS5 modes: the `ps5-dump-forge` command-line tool (see below)

### ps5-dump-forge setup (one time)

Download `ps5-dump-forge-<version>-macos-universal.zip` from its
[releases page](https://github.com/quer3q/ps5-dump-forge/releases), unzip it, and copy the
`ps5-dump-forge` file (not the `.app`) to `/opt/homebrew/bin` or `~/.local/bin`. Unpack also looks
next to its own executable (`Unpack.app/Contents/MacOS/`).

Unpack calls it as `inspect <src> --json --password-stdin` and
`convert <src> --to pkg --kraken <level> --password-stdin [-o out.pkg]` (or `--to exfat` / `--to folder`,
without `--kraken`), and reads its JSON event lines
(`stages` / `progress` / `log` / `done`). An archive password goes on stdin, never on the command line.
Cancel sends SIGTERM so the tool removes its partial `.part` file.

ps5-dump-forge is a separate program under GPL-3.0. Unpack only runs it and does not include it.

## Build

```sh
npm install
npx tauri build              # -> src-tauri/target/release/bundle/macos/Unpack.app
cd src-tauri && cargo test   # tests use a stand-in ps5-dump-forge script
```

Tested against ps5-dump-forge 0.5.6: folder → pkg, zip → pkg, pkg → folder (bytes identical), and
cancel removing the `.part` file for both pkg and folder targets.

## Note

A debug FPKG only installs on a PS5 running homebrew that allows debug packages. Use it with game dumps
you made from your own copies.

## License

[MIT](LICENSE)
