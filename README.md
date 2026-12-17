# 💿 Disc Xplorer

A free, open-source disc image browser, extractor, and dumping tool for **Windows, macOS, and Linux**. Browse files, export audio, inspect sectors, and preserve physical discs — no mounting required for image browsing.

[![GitHub downloads](https://img.shields.io/github/downloads/whatever-industries/disc-xplorer/total?label=Downloads&color=4b70b9)](https://github.com/whatever-industries/disc-xplorer/releases)
[![GitHub stars](https://img.shields.io/github/stars/whatever-industries/disc-xplorer?style=flat&label=Stars&color=d4a017)](https://github.com/whatever-industries/disc-xplorer/stargazers)
[![Latest release](https://img.shields.io/github/v/release/whatever-industries/disc-xplorer?label=Release&color=b180ce)](https://github.com/whatever-industries/disc-xplorer/releases/latest)
[![License: GPL-3.0](https://img.shields.io/badge/License-GPL--3.0-2e8b57)](LICENSE)

## 📥 Download

[![Download](https://img.shields.io/badge/Download-4b70b9?style=for-the-badge)](https://github.com/whatever-industries/disc-xplorer/releases/latest)

Windows (x64 / ARM), macOS (Apple Silicon), and Linux (x64 / ARM). [Version 2.2.0](https://github.com/whatever-industries/disc-xplorer/releases/tag/v2.2.0) is the last release for Intel Macs.

![Disc Xplorer browsing a disc image](docs/screenshot.png)

## ✨ Features

### Browse & extract

- Browse disc images and physical discs; extract individual files, folders, or everything.
- Drag and drop images, including a BIN with a matching CUE, or open associated files directly.
- Batch Extract separates each disc, filesystem, and audio collection into its own folder, using volume labels and CD-TEXT where available.
- Recover deleted files on FAT / FATX; export CD-ROM XA data as file content, with subheaders, or as raw sectors.
- Play audio from disc images and export **WAV, FLAC, MP3, FLAC + MP3**, or a **single FLAC + CUE** album. To save tracks from a physical CD, dump the whole disc first. Look up album tags with MusicBrainz and verify complete audio rips with CTDB.

### Dump & preserve

- Dump physical discs with bundled or external [redumper](https://github.com/superg/redumper), live progress, error counters, and logs.
- Refine existing dumps after restarting; browse completed images.
- Archive logs and Disc Xplorer reports as **7z (ZIP fallback)**; retain recovery files when needed.
- Configure drive compatibility, error handling, read speed, retries, offset correction, skeleton output, and auto-eject.
- Optionally double-dump DVD / Blu-ray discs and compare SHA-256 hashes, keeping both copies.
- Edit redumper options directly in **Manual CLI command mode**.

### Inspect & mount

- **Disc Info:** filesystems, tracks, ISO metadata, and PS1 license strings.
- **Sector View:** hex and ASCII inspection, image comparison, and drag-and-drop on either pane.
- **Dates & Times:** latest overall, file, directory, and volume timestamps.
- **Right-click:** file hashes (CRC32/MD5/SHA-1/SHA-256) and ISO/HFS sector locations.
- **Export File List:** CSV, JSON, TXT, or DFXML.
- Mount images through macOS `hdiutil`, Windows `Mount-DiskImage`, or Linux CDemu; supported formats depend on the platform.

### Convert & organize

- Convert CSO / CISO, ZSO, GCZ, WBFS, WUX / WUD, and GameCube RVZ / WIA to **ISO**; decompress ECM to **BIN**.
- Compress supported images to **CSO / ZSO**, or Wii U ISO / WUD to **WUX**.
- Encrypt or decrypt **PS3 ISO** with a key; extract CD **CHD** to CUE/BIN.
- Merge or split **CUE/BIN** tracks while preserving cue metadata and using Redump track names.
- Queue conversions with progress and cancellation; remove partial output.
- Create **skeletons** from ISO / CUE images.

Mixed-mode discs retain their audio tracks rather than being flattened to ISO / CSO. Wii RVZ / WIA can be read but not converted to ISO.

## 🗂️ Supported formats

### Disc & filesystem images

- **Common:** ISO, IMG, CUE/BIN (single- or multi-file), MDS/MDF, MDX, NRG, CCD/IMG, CDI, GDI, CHD, and ECM; inspect matching CloneCD SUB and LSD/SBI subchannels.
- **Compressed:** CSO / CISO, ZSO / ZISO, GCZ, RVZ, WIA, and UIF.
- **Console:** WBFS, WUX / WUD, WUA, and encrypted or decrypted PS3 ISO (keys from `.ird`, `.dkey`, or `.key`).
- **Preservation:** BlindWrite BWT / B5T / B6T, CIF, redumper `.sdram` / `.sbram`, `.skeleton` / `.skeleton.zst`, and KryoFlux floppy streams.
- **macOS:** CDR / DMG through `hdiutil`. **AaruFormat** `.aaruf` / DiscImageChef `.dicf` are identified; browsing is not yet implemented.

### Filesystems

- **PC & Mac:** ISO 9660 (Joliet, Rock Ridge, High Sierra, El Torito, and Path Table views), UDF, HFS, PC/Mac hybrids, and FAT12 / FAT16.
- **Xbox:** XDVDFS, FATX, and XTAF.
- **Sega Lindbergh:** embedded ISO volumes; encrypted payload files preserved.
- **Nintendo:** GameCube / Wii GCM, Wii U (Common Key required for GM decryption), and Nintendo DS Nitro.
- **Other consoles:** 3DO OperaFS, PC Engine / TurboGrafx-16 CD-ROM, and Philips CD-i.

### Archives

- **ZIP:** stored, deflate, bzip2, LZMA, Zstandard, and Zip64.
- **TAR:** plain, gzip, bzip2, xz, or Zstandard.
- **CAB:** uncompressed and MSZIP. **Valve VPK:** v1 / v2, including multi-part archives.

## 🌐 Languages & appearance

Light and dark themes, with **14 interface languages**: English, Español, Français, Deutsch, Italiano, Polski, Українська, Português (Brasil), 简体中文, 日本語, 한국어, हिन्दी, العربية, Русский.

Choose yours in **Settings → General → Language**.

## 💜 Support

As enthusiasts, we want disc preservation tools to be available to everyone. Disc Xplorer is free and open source, with no paid tier or locked formats. Donations and detailed bug reports help us keep improving it — thank you.

<p align="center">
  <a href="https://www.paypal.com/donate/?business=6HJ3B9NAZZRV2&amp;currency_code=USD&amp;no_recurring=1"><img src="docs/support-paypal.svg" alt="Donate with PayPal" width="124" height="44"></a>
</p>

## 🛠️ Build

Requires Rust (stable), Node.js, and the [Tauri prerequisites](https://tauri.app/start/prerequisites/) for your platform.

```sh
npm install
npm run tauri build
```

For development, run `npm run tauri dev`.

## 🤖 Automation

Inspect and compare images from scripts or an AI client with the read-only JSON CLI and local MCP server. See the [automation guide](docs/AUTOMATION.md).

## 📄 License

Disc Xplorer is free software under the **GNU General Public License v3**. See [LICENSE](LICENSE) and [third-party acknowledgments](docs/ACKNOWLEDGMENTS.md). Bundled library notices are also available in the app.
