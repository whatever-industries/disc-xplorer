Extraction no longer loses files quietly:

- One unreadable file no longer stops the rest of a folder or disc. Everything else is extracted, and the files that failed are listed at the end.
- Extracting a whole Wii U disc now includes the game partition, not just the system one.
- Wii U CAT-R (development) discs open correctly even when a `.key` file sits beside the image.
- Files stored in several pieces on ISO 9660 and HFS discs now extract in full. A file that cannot be read completely is reported instead of being saved short.
- Extracting a folder from an RVZ, WIA, GCZ or WBFS image now keeps every file inside the chosen folder, whatever names the image contains.
- Disc labels containing characters such as `/` or `:` now make a valid folder name.

Files over 4 GiB now show their real size, and comparing RVZ, WIA or GCZ images compares the discs rather than the compressed files.

---

## Download

| Platform |
|----------|
| [**Windows (x64)**](https://github.com/whatever-industries/disc-xplorer/releases/download/v2.1.18/Disc.Xplorer_Windows_x64_v2.1.18.exe) |
| [**Windows (ARM)**](https://github.com/whatever-industries/disc-xplorer/releases/download/v2.1.18/Disc.Xplorer_Windows_ARM_v2.1.18.exe) |
| [**macOS (Apple Silicon)**](https://github.com/whatever-industries/disc-xplorer/releases/download/v2.1.18/Disc.Xplorer_macOS_ARM_v2.1.18.zip) |
| [**macOS (Intel)**](https://github.com/whatever-industries/disc-xplorer/releases/download/v2.1.18/Disc.Xplorer_macOS_x64_v2.1.18.zip) |
| [**Linux (x64)**](https://github.com/whatever-industries/disc-xplorer/releases/download/v2.1.18/Disc.Xplorer_Linux_x64_v2.1.18.AppImage) |
| [**Linux (ARM)**](https://github.com/whatever-industries/disc-xplorer/releases/download/v2.1.18/Disc.Xplorer_Linux_ARM_v2.1.18.AppImage) |
